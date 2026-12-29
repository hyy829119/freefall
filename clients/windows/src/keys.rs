//! Key names to Windows virtual-key codes, and planned events to SendInput
//! records. Pure: no Win32 calls, so it is tested on any OS.
//!
//! Ported from the Windows port in the aievolutionpl/Voice-control-agent fork
//! of Freefall, file `src/freefall/act/windows.py`, MIT licensed
//! (<https://github.com/aievolutionpl/Voice-control-agent/blob/main/LICENSE>):
//! the virtual-key table, extended keys,
//! the 65536-unit absolute pointer mapping, Unicode typing as UTF-16 units and
//! the wheel range check.
//!
//! SendInput posts system input: it moves the user's pointer and goes to the
//! foreground window. Freefall uses it only in drive mode. Background mode
//! acts through UI Automation patterns on the bound target instead.

use freefall_client_core::lines::Button;
use freefall_client_core::plan::{Held, PlannedEvent};

use crate::uia::control;

pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_UNICODE: u32 = 0x0004;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const WHEEL_DELTA: i64 = 120;

/// Left and right Shift, Ctrl, Alt and Windows keys: input must not start
/// while the user holds one, or plain input would become a different
/// shortcut. Side-specific codes, so a key the agent itself holds (left
/// Ctrl for `hold control`) is told apart from the other side.
pub const MODIFIER_VKS: [u16; 8] = [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];

const NAMED: &[(&str, u16)] = &[
    ("delete", 0x08),
    ("backspace", 0x08),
    ("tab", 0x09),
    ("return", 0x0D),
    ("enter", 0x0D),
    ("capslock", 0x14),
    ("escape", 0x1B),
    ("esc", 0x1B),
    ("space", 0x20),
    ("pageup", 0x21),
    ("pagedown", 0x22),
    ("end", 0x23),
    ("home", 0x24),
    ("left", 0x25),
    ("up", 0x26),
    ("right", 0x27),
    ("down", 0x28),
    ("forwarddelete", 0x2E),
    ("help", 0x2F),
    ("cmd", 0x5B),
    ("win", 0x5B),
    ("rightcmd", 0x5C),
    ("shift", 0xA0),
    ("rightshift", 0xA1),
    ("control", 0xA2),
    ("ctrl", 0xA2),
    ("rightcontrol", 0xA3),
    ("option", 0xA4),
    ("alt", 0xA4),
    ("rightoption", 0xA5),
    ("mute", 0xAD),
    ("volumedown", 0xAE),
    ("volumeup", 0xAF),
];

const EXTENDED: &[&str] = &[
    "pageup",
    "pagedown",
    "end",
    "home",
    "left",
    "up",
    "right",
    "down",
    "forwarddelete",
    "cmd",
    "win",
    "rightcmd",
    "rightcontrol",
    "rightoption",
    "mute",
    "volumedown",
    "volumeup",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vk {
    Code(u16),
    /// Punctuation: the code depends on the target window's keyboard layout
    /// (VkKeyScanExW). The real backend resolves it and must refuse a key
    /// that would need extra modifiers.
    NeedsLayout(char),
}

pub fn virtual_key(key: &str) -> Result<Vk, String> {
    let k = key.to_ascii_lowercase();
    if let Some((_, vk)) = NAMED.iter().find(|(n, _)| *n == k) {
        return Ok(Vk::Code(*vk));
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
        && (1..=12).contains(&n)
    {
        return Ok(Vk::Code(0x70 + n - 1));
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Ok(Vk::Code(c.to_ascii_uppercase() as u16)),
        (Some(c), None) => Ok(Vk::NeedsLayout(c)),
        _ => Err(format!("unsupported Windows key: {key}")),
    }
}

/// The virtual keys of [`EXTENDED`], for messages built from a code.
pub const EXTENDED_VKS: [u16; 16] = [
    0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2E, 0x5B, 0x5C, 0xA3, 0xA5, 0xAD, 0xAE, 0xAF,
];

pub fn is_extended(key: &str) -> bool {
    EXTENDED.contains(&key.to_ascii_lowercase().as_str())
}

/// A global pixel to SendInput's 0..65535 absolute space over the virtual
/// desktop (`origin`, `size` from SM_X/YVIRTUALSCREEN, SM_CX/CYVIRTUALSCREEN),
/// aiming inside the target pixel.
pub fn absolute(point: f64, origin: i32, size: i32) -> Result<i32, String> {
    let pixel = point.floor() as i64 - origin as i64;
    if !(0 < size && size <= 65536 && 0 <= pixel && pixel < size as i64) {
        return Err("pointer outside the addressable Windows desktop".into());
    }
    Ok((((pixel as f64 + 0.5) * 65536.0 / size as f64) - 0.5).ceil() as i32)
}

pub fn utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// One piece of typed text: a virtual key, or a UTF-16 unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    Key(u16),
    Unit(u16),
}

/// Typed text as Windows should receive it: line breaks as VK_RETURN (CRLF
/// is one) and tabs as VK_TAB, since most controls ignore a raw LF or TAB
/// unit; every other character as its UTF-16 units, surrogate pairs included.
pub fn typed(text: &str) -> Vec<Typed> {
    let mut out = Vec::new();
    let mut buf = [0u16; 2];
    for ch in text.replace("\r\n", "\n").chars() {
        match ch {
            '\n' | '\r' => out.push(Typed::Key(VK_RETURN)),
            '\t' => out.push(Typed::Key(VK_TAB)),
            _ => out.extend(ch.encode_utf16(&mut buf).iter().map(|&u| Typed::Unit(u))),
        }
    }
    out
}

/// Drive mode's pause between typed characters, in milliseconds (public
/// #939). One `SendInput` burst of KEYEVENTF_UNICODE records dropped and
/// repeated characters in Windows 11 Notepad while SendInput accepted every
/// record (a classic EDIT control took the same burst exactly). On the
/// reporter's machine, 1 character per call with a ~15 ms pause was exact in
/// 30 of 30 runs, 8-character batches in 14 of 30, one batch in 3 of 10.
pub const TYPE_GAP_MS: u64 = 15;
/// All the pauses of one typed line together stay within this budget, so a
/// line of the longest length the brain sends (`MAX_TYPE_CHARS`) ends well
/// inside the brain's 30 s wait for the command's result: lines over 801
/// characters get a shorter pause (6 ms at 2,000). Pauses under 15 ms are not
/// measured in Notepad yet.
pub const TYPE_BUDGET_MS: u64 = 12_000;

/// The pause between the characters of a line of `chars` characters.
pub fn type_gap_ms(chars: usize) -> u64 {
    if chars < 2 {
        return TYPE_GAP_MS;
    }
    (TYPE_BUDGET_MS / (chars as u64 - 1)).clamp(1, TYPE_GAP_MS)
}

/// Drive mode types one character per SendInput call, with `type_gap_ms`
/// between characters: each `Unicode` event becomes one event per character
/// with a pause between them, and `drive` sends each run between pauses as
/// its own call. The flags say which sleeps are those pauses (`drive` checks
/// for a stop there). A character is never split (a surrogate pair stays in
/// one call), and CR LF stays one Return, as `typed` sends it. Grapheme
/// clusters of several characters (ZWJ emoji, flags, combining accents) do
/// go out over several calls.
pub fn pace_typing(events: &[PlannedEvent]) -> (Vec<PlannedEvent>, Vec<bool>) {
    let mut out = Vec::with_capacity(events.len());
    let mut gap = Vec::with_capacity(events.len());
    for e in events {
        let PlannedEvent::Unicode { text } = e else {
            out.push(e.clone());
            gap.push(false);
            continue;
        };
        let text = text.replace("\r\n", "\n");
        let ms = type_gap_ms(text.chars().count());
        for (i, ch) in text.chars().enumerate() {
            if i > 0 {
                out.push(PlannedEvent::Sleep { ms });
                gap.push(true);
            }
            out.push(PlannedEvent::Unicode { text: ch.to_string() });
            gap.push(false);
        }
    }
    (out, gap)
}

/// What drive mode checks before each typed character after the first
/// (#939 review): a 2,000-character line types for seconds, and Esc twice,
/// a takeover, held modifiers and the window in front are otherwise only
/// looked at between commands. Any change stops the line.
pub struct TypingWatch<'a> {
    /// A count of user input the hooks saw (key or button down, scroll);
    /// any change since the line began stops it, and so does `u64::MAX`,
    /// which the caller reports when the hooks are lost.
    pub user_input: &'a dyn Fn() -> u64,
    /// `modifier_guard` for the keys held now, given what the agent holds.
    pub modifiers: &'a dyn Fn(&Held) -> Result<(), String>,
    /// The window in front now.
    pub front: &'a dyn Fn() -> isize,
    /// Private mode: whether that window is the bound app's (always true otherwise).
    pub on_target: &'a dyn Fn(isize) -> bool,
    input_at_start: u64,
    window: Option<isize>,
}

impl<'a> TypingWatch<'a> {
    /// Takes the user-input count now: create it before the batch is sent.
    pub fn new(
        user_input: &'a dyn Fn() -> u64,
        modifiers: &'a dyn Fn(&Held) -> Result<(), String>,
        front: &'a dyn Fn() -> isize,
        on_target: &'a dyn Fn(isize) -> bool,
    ) -> Self {
        TypingWatch {
            user_input,
            modifiers,
            front,
            on_target,
            input_at_start: user_input(),
            window: None,
        }
    }

    /// Ok while typing may go on. The window in front is taken at the first
    /// check, after the line's first character, so a click earlier in the
    /// same batch may still bring a window forward.
    pub fn check(&mut self, held: &Held) -> Result<(), String> {
        let input = (self.user_input)();
        if input == u64::MAX {
            return Err("interrupted: the input hooks are lost".into());
        }
        if input != self.input_at_start {
            return Err("interrupted: user input while typing".into());
        }
        (self.modifiers)(held)?;
        let now = (self.front)();
        if !(self.on_target)(now) {
            return Err("off_target_window: the target app is no longer in front".into());
        }
        match self.window {
            None => self.window = Some(now),
            Some(w) if w != now => {
                return Err("off_target_window: another window came to the front while typing".into());
            }
            Some(_) => {}
        }
        Ok(())
    }
}

/// Longest field or document read back through UI Automation after Drive
/// typing (#939 / #1072). Longer documents skip readback rather than copying
/// megabytes across COM or false-failing past the truncation point.
pub const MAX_READBACK_CHARS: usize = 65_536;
/// How long Drive typing waits for the focused control's UIA text to settle
/// after the last SendInput call, and the poll interval within that window.
pub const READBACK_WAIT_MS: u64 = 300;
pub const READBACK_STEP_MS: u64 = 25;

/// The focused control's text before Drive typing (#939 / #1072), read only
/// when UI Automation exposes a non-password text control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSnapshot {
    pub text: String,
    /// Selected text before typing when UIA TextPattern reports a single
    /// selection range (`Some("")` = caret with no selection, `None` = unknown,
    /// as on ValuePattern-only controls).
    pub selection: Option<String>,
}

/// Control types whose text can be read back to verify Drive `type`: plain
/// edits, editable combo boxes and documents (such as Windows 11 Notepad).
/// Buttons, list items and custom canvases are skipped.
pub fn reads_back_control(control_type: i32) -> bool {
    matches!(control_type, control::EDIT | control::COMBO_BOX | control::DOCUMENT)
}

/// The literal text a Drive batch is expected to insert when readback applies,
/// or `None` to skip verification. Skips batches with held keys/buttons, mixed
/// pointer/key events (which may shift focus or edit text), control characters
/// (`\n`, `\r`, `\t`, etc. can submit a form or move focus) and strings past
/// `MAX_READBACK_CHARS`.
pub fn readback_target(events: &[PlannedEvent], held: &Held) -> Option<String> {
    if !held.is_empty() {
        return None;
    }
    let mut expected = String::new();
    for e in events {
        match e {
            PlannedEvent::Unicode { text } => expected.push_str(text),
            PlannedEvent::Sleep { .. } => {}
            _ => return None,
        }
    }
    if expected.is_empty() || expected.chars().any(char::is_control) || expected.chars().count() > MAX_READBACK_CHARS {
        return None;
    }
    Some(expected)
}

pub fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

fn common_prefix_bytes(a: &str, b: &str) -> usize {
    let mut n = 0;
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca != cb {
            break;
        }
        n += ca.len_utf8();
    }
    n
}

fn common_suffix_bytes(a: &str, b: &str) -> usize {
    let mut n = 0;
    for (ca, cb) in a.chars().rev().zip(b.chars().rev()) {
        if ca != cb {
            break;
        }
        n += ca.len_utf8();
    }
    n
}

/// Whether `after` equals `before` with `expected` inserted at the caret (or
/// replacing the pre-existing selection). Used after Drive typing (#939 / #1072)
/// so dropped or repeated characters report a failure instead of `ok=true`.
pub fn typed_text_arrived(before: &FieldSnapshot, after: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return true;
    }
    let before_text = normalize_newlines(&before.text);
    let after_text = normalize_newlines(after);
    let p = common_prefix_bytes(&before_text, &after_text);
    let s = common_suffix_bytes(&before_text, &after_text);

    let (deleted, required_sel) = match before.selection.as_deref() {
        Some(raw_sel) => {
            let sel = normalize_newlines(raw_sel);
            if sel.len() > before_text.len() || after_text.len() + sel.len() != before_text.len() + expected.len() {
                return false;
            }
            (sel.len(), Some(sel))
        }
        None => {
            // Selection unknown (ValuePattern-only): unchanged text means
            // nothing arrived; otherwise allow insertion or replacing one span.
            if after_text == before_text
                || after_text.len() < expected.len()
                || after_text.len() > before_text.len() + expected.len()
            {
                return false;
            }
            (before_text.len() + expected.len() - after_text.len(), None)
        }
    };

    let min_i = before_text.len().saturating_sub(deleted + s);
    let max_i = p.min(before_text.len().saturating_sub(deleted));
    if min_i > max_i {
        return false;
    }
    let mut lo = min_i;
    while lo <= max_i && !after_text.is_char_boundary(lo) {
        lo += 1;
    }
    let mut hi = max_i;
    while hi >= lo && !after_text.is_char_boundary(hi) {
        if hi == 0 {
            return false;
        }
        hi -= 1;
    }
    if lo > hi {
        return false;
    }

    let mut pos = lo;
    while pos <= hi {
        let Some(rel) = after_text[pos..].find(expected) else {
            return false;
        };
        let i = pos + rel;
        if i > hi {
            return false;
        }
        let ok = match required_sel.as_deref() {
            Some("") => true,
            Some(sel) => before_text.get(i..i + sel.len()) == Some(sel),
            None => before_text.is_char_boundary(i + deleted),
        };
        if ok {
            return true;
        }
        let step = after_text[i..].chars().next().map_or(1, char::len_utf8);
        pos = i + step;
    }
    false
}

/// Poll the focused control's text after Drive typing until `expected` has
/// arrived or `READBACK_WAIT_MS` passes (#939 / #1072). Returns `Ok(())`
/// immediately when `read_after` yields `None` (the control disappeared, focus
/// moved, became a password field, or the user intervened) so verification
/// never false-fails when UI Automation cannot read the field. Error messages
/// never include field or typed text.
pub fn verify_typed(
    before: &FieldSnapshot,
    expected: &str,
    read_after: &mut dyn FnMut() -> Option<String>,
    sleep: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let mut waited = 0u64;
    loop {
        let Some(after) = read_after() else {
            return Ok(());
        };
        if typed_text_arrived(before, &after, expected) {
            return Ok(());
        }
        if waited >= READBACK_WAIT_MS {
            return Err("input: typed text did not arrive in the focused field".into());
        }
        let step = READBACK_STEP_MS.min(READBACK_WAIT_MS - waited);
        sleep(step);
        waited += step;
    }
}

/// One SendInput INPUT record, before it becomes the Win32 struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Mouse { dx: i32, dy: i32, data: i32, flags: u32 },
    Key { vk: u16, scan: u16, flags: u32 },
    Sleep { ms: u64 },
}

/// The virtual desktop: `[x, y, width, height]` in physical pixels.
pub type VirtualScreen = [i32; 4];

fn buttons(b: Button) -> (u32, u32) {
    match b {
        Button::Left => (0x0002, 0x0004),
        Button::Right => (0x0008, 0x0010),
        Button::Middle => (0x0020, 0x0040),
    }
}

/// `dwExtraInfo` of every INPUT record the agent sends: the low-level hooks
/// see it and the arbiter ignores the agent's own input.
pub const EXTRA_INFO: usize = freefall_client_core::safety::EVENT_TAG as usize;

/// Drive mode never starts while the user holds Shift, Ctrl, Alt or Win:
/// plain agent input would combine with it into another shortcut.
/// `is_down` answers GetAsyncKeyState's high bit for a virtual key, which
/// also reports keys the agent injected; `agent_holds` are those
/// ([`held_vks`]) and are left out.
pub fn modifier_guard(is_down: &dyn Fn(u16) -> bool, agent_holds: &[u16]) -> Result<(), String> {
    if MODIFIER_VKS.iter().any(|vk| !agent_holds.contains(vk) && is_down(*vk)) {
        return Err("bad_command: release Shift, Ctrl, Alt and Win before Freefall types".into());
    }
    Ok(())
}

/// The virtual keys of the keys the agent holds.
pub fn held_vks(held: &Held) -> Vec<u16> {
    held.keys()
        .iter()
        .filter_map(|k| match virtual_key(k) {
            Ok(Vk::Code(vk)) => Some(vk),
            _ => None,
        })
        .collect()
}

/// Private mode in drive: every point the pointer moves to, presses or
/// scrolls at must be on the bound app's own window (`on_target`, from
/// WindowFromPoint), and keys go out only while that app is in front
/// (`keys_on_target`). Checked for the whole batch before anything is sent.
/// Releasing (key up, button up) is always allowed. `cursor` is where the
/// pointer is now.
pub fn require_on_target(
    events: &[PlannedEvent],
    cursor: (f64, f64),
    on_target: &dyn Fn(f64, f64) -> bool,
    keys_on_target: bool,
) -> Result<(), String> {
    let mut at = cursor;
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                at = (*x, *y);
                if !on_target(*x, *y) {
                    return Err("off_target_window".into());
                }
            }
            PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. } if !on_target(at.0, at.1) => {
                return Err("off_target_window".into());
            }
            PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } if !keys_on_target => {
                return Err("off_target_window: the target app is not in front".into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// UIPI elevation guard for Windows Drive mode: a standard (non-elevated)
/// Freefall process cannot inject mouse presses, scrolls, drags, or keystrokes
/// into an administrator-elevated window — Windows silently drops the input.
/// Checking before `SendInput` prevents wasted blind retries and gives the user
/// an immediate, actionable reason.
///
/// Releasing (`KeyUp`, `MouseUp`) is NEVER blocked so the kill switch and
/// `release_all` always leave every held key/button up.
pub fn require_not_elevated(
    events: &[PlannedEvent],
    cursor: (f64, f64),
    client_elevated: Option<bool>,
    elevated_at: &dyn Fn(f64, f64) -> Option<String>,
    elevated_foreground: &dyn Fn() -> Option<String>,
) -> Result<(), String> {
    if client_elevated == Some(true) {
        return Ok(());
    }
    let fmt_err = |app: String| {
        let label = app.trim();
        let who = if label.is_empty() {
            "an administrator window"
        } else {
            label
        };
        format!(
            "uipi: {who} runs as administrator and blocks input from standard Freefall; \
             act on it yourself or restart Freefall as administrator"
        )
    };
    let mut at = cursor;
    let mut dragging = false;
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                at = (*x, *y);
                if dragging && let Some(app) = elevated_at(at.0, at.1) {
                    return Err(fmt_err(app));
                }
            }
            PlannedEvent::MouseDown { .. } => {
                dragging = true;
                if let Some(app) = elevated_at(at.0, at.1) {
                    return Err(fmt_err(app));
                }
            }
            PlannedEvent::MouseUp { .. } => {
                dragging = false;
            }
            PlannedEvent::Scroll { .. } => {
                if let Some(app) = elevated_at(at.0, at.1) {
                    return Err(fmt_err(app));
                }
            }
            PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } => {
                if let Some(app) = elevated_foreground() {
                    return Err(fmt_err(app));
                }
            }
            PlannedEvent::KeyUp { .. } | PlannedEvent::Sleep { .. } => {}
        }
    }
    Ok(())
}

/// Smooth OS pointer glide parameters for Drive mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlideConfig {
    pub enabled: bool,
    /// Multiplier from `CursorSpeed::factor()` (Slow=0.65, Normal=1.0, Fast=1.6).
    pub speed_factor: f64,
}

impl Default for GlideConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            speed_factor: 1.0,
        }
    }
}

/// Minimum distance (physical pixels) before Drive mode interpolates a glide.
pub const GLIDE_MIN_PX: f64 = 12.0;

/// What kind of pause sits at index `i` of a paced Drive batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseKind {
    /// Explicit `wait` sleep (not a per-step check).
    Explicit,
    /// Inter-character typing pause (`TypingWatch` checks modifiers, input, front window).
    Typing,
    /// Inter-step pointer glide pause (aborts immediately on Esc / Stop / user takeover).
    Glide,
}

/// Pure minimum-jerk pointer trajectory from `from` to `to`.
/// Returns `(x, y, sleep_ms)` steps ending on exact `(to.0, to.1)`.
/// When `curved` is true (free moves, not drags), adds a subtle perpendicular
/// arc that vanishes smoothly at both endpoints.
pub fn glide_path(from: (f64, f64), to: (f64, f64), speed_factor: f64, curved: bool) -> Vec<(f64, f64, u64)> {
    if !from.0.is_finite() || !from.1.is_finite() || !to.0.is_finite() || !to.1.is_finite() {
        return vec![(to.0, to.1, 0)];
    }
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let dist = dx.hypot(dy);
    if dist < GLIDE_MIN_PX {
        return vec![(to.0, to.1, 0)];
    }
    let speed = if speed_factor.is_finite() {
        speed_factor.clamp(0.4, 2.5)
    } else {
        1.0
    };
    let total_ms = ((80.0 + dist.sqrt() * 8.0).clamp(90.0, 260.0) / speed).clamp(50.0, 360.0);
    let steps = (total_ms / 12.0).round().clamp(4.0, 28.0) as usize;
    let step_ms = (total_ms / steps as f64).round().clamp(6.0, 20.0) as u64;
    let arc_amp = if curved { (dist * 0.035).min(22.0) } else { 0.0 };
    let nx = -dy / dist;
    let ny = dx / dist;
    let mut pts = Vec::with_capacity(steps);
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let t3 = t * t * t;
        let u = t3 * (10.0 - 15.0 * t + 6.0 * t * t);
        let (x, y) = if i == steps {
            (to.0, to.1)
        } else {
            let bend = arc_amp * (std::f64::consts::PI * u).sin();
            (from.0 + dx * u + nx * bend, from.1 + dy * u + ny * bend)
        };
        pts.push((x, y, if i == steps { 0 } else { step_ms }));
    }
    pts
}

/// Expand `MouseMove` events into smooth minimum-jerk glide steps when
/// `glide.enabled` is true. Tracks whether a mouse button is currently down
/// (already held or pressed earlier in `events`) so drags stay straight-line.
/// Any intermediate step where `allow_intermediate(x, y)` returns false is
/// skipped, keeping Private mode strictly on target windows.
pub fn expand_glide(
    events: &[PlannedEvent],
    start: Option<(f64, f64)>,
    already_dragging: bool,
    glide: GlideConfig,
    allow_intermediate: &dyn Fn(f64, f64) -> bool,
) -> (Vec<PlannedEvent>, Vec<PauseKind>) {
    let (paced, typing_gaps) = pace_typing(events);
    if !glide.enabled {
        let kinds = typing_gaps
            .into_iter()
            .map(|g| if g { PauseKind::Typing } else { PauseKind::Explicit })
            .collect();
        return (paced, kinds);
    }
    let mut out = Vec::with_capacity(paced.len());
    let mut kinds = Vec::with_capacity(paced.len());
    let mut cur = start;
    let mut dragging = already_dragging;
    for (e, is_typing_gap) in paced.into_iter().zip(typing_gaps) {
        match &e {
            PlannedEvent::MouseMove { x, y } => {
                let to = (*x, *y);
                if let Some(from) = cur {
                    let steps = glide_path(from, to, glide.speed_factor, !dragging);
                    let last_idx = steps.len().saturating_sub(1);
                    for (idx, (px, py, ms)) in steps.into_iter().enumerate() {
                        let is_last = idx == last_idx;
                        if !is_last && !allow_intermediate(px, py) {
                            continue;
                        }
                        out.push(PlannedEvent::MouseMove { x: px, y: py });
                        kinds.push(PauseKind::Explicit);
                        if ms > 0 {
                            out.push(PlannedEvent::Sleep { ms });
                            kinds.push(PauseKind::Glide);
                        }
                    }
                } else {
                    out.push(e);
                    kinds.push(PauseKind::Explicit);
                }
                cur = Some(to);
            }
            PlannedEvent::MouseDown { .. } => {
                dragging = true;
                out.push(e);
                kinds.push(PauseKind::Explicit);
            }
            PlannedEvent::MouseUp { .. } => {
                dragging = false;
                out.push(e);
                kinds.push(PauseKind::Explicit);
            }
            _ => {
                out.push(e);
                kinds.push(if is_typing_gap {
                    PauseKind::Typing
                } else {
                    PauseKind::Explicit
                });
            }
        }
    }
    (out, kinds)
}

/// Drive mode, pure. Plans every event's records first (an unknown key
/// refuses the whole batch before anything is sent), then sends them in
/// SendInput batches split at sleeps. `send` returns how many records
/// Windows accepted. `held` follows each event whose records all went out.
/// When Windows cuts a batch short (UIPI, a secure desktop), it lets go of
/// everything the agent holds, including a key left down in the middle of
/// an event (a Unicode character), and returns an error. Typed text goes one
/// character per call (`pace_typing`, public #939). Each pause between typed
/// characters goes through `pause`, which sleeps and then checks that typing
/// may go on (`TypingWatch`); when it says no, everything held is let go and
/// the error is returned, so a stop lands within one pause.
pub fn drive(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
    held: &mut Held,
    send: &mut dyn FnMut(&[Record]) -> usize,
    sleep: &mut dyn FnMut(u64),
    pause: &mut dyn FnMut(u64, &Held) -> Result<(), String>,
) -> Result<(), String> {
    drive_with_glide(
        events,
        screen,
        layout,
        held,
        None,
        GlideConfig {
            enabled: false,
            speed_factor: 1.0,
        },
        &|_, _| true,
        send,
        sleep,
        pause,
        &mut |_, _| Ok(()),
    )
}

/// [`drive`] with optional smooth pointer glide interpolation and separate
/// per-step abort checks for glide pauses (`glide_pause`).
#[allow(clippy::too_many_arguments)]
pub fn drive_with_glide(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
    held: &mut Held,
    cursor_start: Option<(f64, f64)>,
    glide: GlideConfig,
    allow_intermediate: &dyn Fn(f64, f64) -> bool,
    send: &mut dyn FnMut(&[Record]) -> usize,
    sleep: &mut dyn FnMut(u64),
    pause: &mut dyn FnMut(u64, &Held) -> Result<(), String>,
    glide_pause: &mut dyn FnMut(u64, &Held) -> Result<(), String>,
) -> Result<(), String> {
    let already_dragging = held.names().iter().any(|n| n.starts_with("mouse_"));
    let (paced, kinds) = expand_glide(events, cursor_start, already_dragging, glide, allow_intermediate);
    let events = &paced[..];
    let per_event: Vec<Vec<Record>> = events
        .iter()
        .map(|e| records_with(std::slice::from_ref(e), screen, layout))
        .collect::<Result<_, _>>()?;
    let mut i = 0;
    while i < events.len() {
        if let PlannedEvent::Sleep { ms } = events[i] {
            let check = match kinds[i] {
                PauseKind::Explicit => {
                    sleep(ms);
                    Ok(())
                }
                PauseKind::Typing => pause(ms, held),
                PauseKind::Glide => glide_pause(ms, held),
            };
            if let Err(e) = check {
                let release = let_go_records(held, screen, layout);
                held.clear();
                if !release.is_empty() {
                    send(&release);
                }
                return Err(e);
            }
            i += 1;
            continue;
        }
        let end = (i..events.len())
            .find(|&k| matches!(events[k], PlannedEvent::Sleep { .. }))
            .unwrap_or(events.len());
        let batch: Vec<Record> = per_event[i..end].iter().flatten().cloned().collect();
        let sent = if batch.is_empty() {
            0
        } else {
            send(&batch).min(batch.len())
        };
        let mut left = sent;
        let mut dangling = Vec::new();
        for k in i..end {
            let n = per_event[k].len();
            if left >= n {
                held.apply(&events[k]);
                left -= n;
            } else {
                dangling = ups_for(&per_event[k][..left]);
                break;
            }
        }
        if sent < batch.len() {
            let mut release = dangling;
            release.extend(let_go_records(held, screen, layout));
            held.clear();
            if !release.is_empty() {
                send(&release);
            }
            return Err("input: SendInput was blocked part way (UIPI or a secure desktop); held keys released".into());
        }
        i = end;
    }
    Ok(())
}

/// Records that let go of everything in `held`.
pub fn release_records(held: &Held, screen: VirtualScreen, layout: &dyn Fn(char) -> Option<i16>) -> Vec<Record> {
    records_each(&held.release_events(), screen, layout)
}

/// Records a stop lets go with: a held button moves back to where it went
/// down first (`Held::let_go_events`).
pub fn let_go_records(held: &Held, screen: VirtualScreen, layout: &dyn Fn(char) -> Option<i16>) -> Vec<Record> {
    records_each(&held.let_go_events(), screen, layout)
}

fn records_each(events: &[PlannedEvent], screen: VirtualScreen, layout: &dyn Fn(char) -> Option<i16>) -> Vec<Record> {
    events
        .iter()
        .filter_map(|e| records_with(std::slice::from_ref(e), screen, layout).ok())
        .flatten()
        .collect()
}

/// Key-up and button-up records for what a cut-short prefix left down.
fn ups_for(prefix: &[Record]) -> Vec<Record> {
    let mut down: Vec<Record> = Vec::new();
    for r in prefix {
        match *r {
            Record::Key { vk, scan, flags } if flags & KEYEVENTF_KEYUP == 0 => {
                down.push(Record::Key { vk, scan, flags })
            }
            Record::Key { vk, scan, .. } => {
                down.retain(|d| !matches!(*d, Record::Key { vk: v, scan: s, .. } if v == vk && s == scan))
            }
            Record::Mouse { flags, .. } => {
                for (dn, up) in [(0x0002, 0x0004), (0x0008, 0x0010), (0x0020, 0x0040)] {
                    if flags & dn != 0 {
                        down.push(Record::Mouse {
                            dx: 0,
                            dy: 0,
                            data: 0,
                            flags: up,
                        });
                    }
                    if flags & up != 0 {
                        down.retain(|d| !matches!(*d, Record::Mouse { flags: f, .. } if f == up));
                    }
                }
            }
            Record::Sleep { .. } => {}
        }
    }
    down.into_iter()
        .rev()
        .map(|r| match r {
            Record::Key { vk, scan, flags } => Record::Key {
                vk,
                scan,
                flags: flags | KEYEVENTF_KEYUP,
            },
            other => other,
        })
        .collect()
}

/// A VkKeyScanExW result for `c` (low byte the virtual key, high byte the
/// shift state; -1 when the layout has no key for it) to a virtual key.
/// Keys that need Shift, Ctrl or Alt on this layout are refused: the plan
/// presses exactly the keys it names.
pub fn layout_vk(c: char, scan: i16) -> Result<u16, String> {
    if scan == -1 {
        return Err(format!("key {c:?} is not on the target's keyboard layout"));
    }
    let [vk, shift] = (scan as u16).to_le_bytes();
    if shift & 0x07 != 0 {
        return Err(format!(
            "key {c:?} needs a modifier on the target's keyboard layout; use type \"{c}\""
        ));
    }
    Ok(vk as u16)
}

/// Planned events to SendInput records. Keys that need the target's layout
/// are refused here; the real backend resolves them first.
pub fn records(events: &[PlannedEvent], screen: VirtualScreen) -> Result<Vec<Record>, String> {
    records_with(events, screen, &|_| None)
}

/// [`records`] with a keyboard layout: `layout` answers VkKeyScanExW for a
/// punctuation key on the target's layout (None: no layout, refuse).
pub fn records_with(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
) -> Result<Vec<Record>, String> {
    let mut out = Vec::new();
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => out.push(Record::Mouse {
                dx: absolute(*x, screen[0], screen[2])?,
                dy: absolute(*y, screen[1], screen[3])?,
                data: 0,
                flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            }),
            PlannedEvent::MouseDown { button } => out.push(Record::Mouse {
                dx: 0,
                dy: 0,
                data: 0,
                flags: buttons(*button).0,
            }),
            PlannedEvent::MouseUp { button } => out.push(Record::Mouse {
                dx: 0,
                dy: 0,
                data: 0,
                flags: buttons(*button).1,
            }),
            PlannedEvent::Scroll { dx, dy } => {
                // Positive wheel deltas scroll up or right; the value is a signed 16-bit count.
                // Checked: a huge or i64::MIN distance must be refused, not overflow.
                let reach = dx
                    .checked_abs()
                    .zip(dy.checked_abs())
                    .and_then(|(a, b)| a.max(b).checked_mul(WHEEL_DELTA));
                if !matches!(reach, Some(r) if r <= 32767) {
                    return Err("scroll distance exceeds the Windows wheel range".into());
                }
                for (flags, lines) in [(MOUSEEVENTF_WHEEL, *dy), (MOUSEEVENTF_HWHEEL, -*dx)] {
                    if lines != 0 {
                        out.push(Record::Mouse {
                            dx: 0,
                            dy: 0,
                            data: (lines * WHEEL_DELTA) as i32,
                            flags,
                        });
                    }
                }
            }
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                let vk = match virtual_key(key)? {
                    Vk::Code(vk) => vk,
                    Vk::NeedsLayout(c) => match layout(c) {
                        Some(scan) => layout_vk(c, scan)?,
                        None => return Err(format!("key {c:?} needs the target's keyboard layout")),
                    },
                };
                let mut flags = if is_extended(key) { KEYEVENTF_EXTENDEDKEY } else { 0 };
                if matches!(e, PlannedEvent::KeyUp { .. }) {
                    flags |= KEYEVENTF_KEYUP;
                }
                out.push(Record::Key { vk, scan: 0, flags });
            }
            PlannedEvent::Unicode { text } => {
                // UTF-16 units straight to the window: the clipboard and the
                // user's layout stay untouched; surrogate pairs included.
                // Line breaks and tabs go as Return and Tab keys (keys::typed).
                for piece in typed(text) {
                    let (vk, scan, flags) = match piece {
                        Typed::Key(vk) => (vk, 0, 0),
                        Typed::Unit(unit) => (0, unit, KEYEVENTF_UNICODE),
                    };
                    out.push(Record::Key { vk, scan, flags });
                    out.push(Record::Key {
                        vk,
                        scan,
                        flags: flags | KEYEVENTF_KEYUP,
                    });
                }
            }
            PlannedEvent::Sleep { ms } => out.push(Record::Sleep { ms: *ms }),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_letters_function_and_layout_keys() {
        assert_eq!(virtual_key("return").unwrap(), Vk::Code(0x0D));
        assert_eq!(virtual_key("cmd").unwrap(), Vk::Code(0x5B));
        assert_eq!(virtual_key("a").unwrap(), Vk::Code(0x41));
        assert_eq!(virtual_key("7").unwrap(), Vk::Code(0x37));
        assert_eq!(virtual_key("F12").unwrap(), Vk::Code(0x7B));
        assert_eq!(virtual_key(";").unwrap(), Vk::NeedsLayout(';'));
        assert!(virtual_key("f13").is_err());
        assert!(virtual_key("hyper").is_err());
        assert!(is_extended("left") && !is_extended("a"));
        for k in EXTENDED {
            let Vk::Code(vk) = virtual_key(k).unwrap() else {
                panic!("{k}")
            };
            assert!(EXTENDED_VKS.contains(&vk), "{k} {vk:#x}");
        }
    }

    #[test]
    fn absolute_mapping_hits_the_pixel_and_refuses_outside() {
        assert_eq!(absolute(0.0, 0, 1920).unwrap(), 17);
        assert_eq!(absolute(1919.9, 0, 1920).unwrap(), 65519);
        assert_eq!(absolute(-1920.0, -1920, 3840).unwrap(), 9);
        assert!(absolute(1920.0, 0, 1920).is_err());
        assert!(absolute(-1.0, 0, 1920).is_err());
        assert!(absolute(0.0, 0, 70000).is_err());
    }

    #[test]
    fn records_for_a_click_a_combo_text_and_scroll() {
        let screen = [0, 0, 1920, 1080];
        let ev = |e| vec![e];
        let r = records(&ev(PlannedEvent::MouseMove { x: 960.0, y: 540.0 }), screen).unwrap();
        assert_eq!(
            r,
            vec![Record::Mouse {
                dx: 32785,
                dy: 32798,
                data: 0,
                flags: 0xC001
            }]
        );
        let r = records(
            &[
                PlannedEvent::KeyDown { key: "control".into() },
                PlannedEvent::KeyUp { key: "right".into() },
            ],
            screen,
        )
        .unwrap();
        assert_eq!(
            r,
            vec![
                Record::Key {
                    vk: 0xA2,
                    scan: 0,
                    flags: 0
                },
                Record::Key {
                    vk: 0x27,
                    scan: 0,
                    flags: 3
                }
            ]
        );
        let r = records(&ev(PlannedEvent::Unicode { text: "é😀".into() }), screen).unwrap();
        assert_eq!(r.len(), 6, "one BMP unit plus a surrogate pair, down and up each");
        let r = records(&ev(PlannedEvent::Scroll { dx: 1, dy: -2 }), screen).unwrap();
        assert_eq!(
            r,
            vec![
                Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: -240,
                    flags: MOUSEEVENTF_WHEEL
                },
                Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: -120,
                    flags: MOUSEEVENTF_HWHEEL
                },
            ]
        );
        assert!(records(&ev(PlannedEvent::Scroll { dx: 0, dy: 300 }), screen).is_err());
        for (dx, dy) in [(i64::MAX, 0), (0, i64::MIN), (i64::MIN, i64::MIN), (i64::MAX / 100, 1)] {
            assert!(
                records(&ev(PlannedEvent::Scroll { dx, dy }), screen).is_err(),
                "{dx} {dy}"
            );
        }
        assert_eq!(
            records(&ev(PlannedEvent::Scroll { dx: 0, dy: 273 }), screen)
                .unwrap()
                .len(),
            1
        );
        assert!(records(&ev(PlannedEvent::KeyDown { key: ";".into() }), screen).is_err());
    }

    #[test]
    fn layout_keys_resolve_without_extra_modifiers() {
        // US layout: ';' is VK_OEM_1 (0xBA) unshifted; ':' needs Shift (0x01BA).
        assert_eq!(layout_vk(';', 0x00BA).unwrap(), 0xBA);
        assert!(layout_vk(':', 0x01BA).is_err());
        assert!(layout_vk('@', 0x0632).is_err(), "AltGr (ctrl+alt) refused");
        assert!(layout_vk('§', -1).is_err());
        let screen = [0, 0, 1920, 1080];
        let us = |c: char| Some(if c == ';' { 0x00BA } else { 0x01BA });
        let r = records_with(&[PlannedEvent::KeyDown { key: ";".into() }], screen, &us).unwrap();
        assert_eq!(
            r,
            vec![Record::Key {
                vk: 0xBA,
                scan: 0,
                flags: 0
            }]
        );
        assert!(records_with(&[PlannedEvent::KeyDown { key: ":".into() }], screen, &us).is_err());
    }

    #[test]
    fn modifier_guard_refuses_while_the_user_holds_one() {
        assert!(modifier_guard(&|_| false, &[]).is_ok());
        assert!(modifier_guard(&|vk| vk == 0xA2, &[]).is_err(), "left ctrl held");
        assert!(modifier_guard(&|vk| vk == 0xA3, &[]).is_err(), "right ctrl held");
        assert!(modifier_guard(&|vk| vk == 0x5C, &[]).is_err(), "right win held");
        assert!(
            modifier_guard(&|vk| vk == 0x41, &[]).is_ok(),
            "a letter is not a modifier"
        );
        assert_eq!(EXTRA_INFO as i64, freefall_client_core::safety::EVENT_TAG);
    }

    #[test]
    fn keys_the_agent_holds_are_left_out_of_the_guard() {
        // `hold control` went out: GetAsyncKeyState now reports left ctrl down.
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "control".into() });
        let agent = held_vks(&held);
        assert_eq!(agent, vec![0xA2]);
        let left_ctrl_down = |vk: u16| vk == 0xA2;
        assert!(
            modifier_guard(&left_ctrl_down, &agent).is_ok(),
            "the agent's own hold does not block it"
        );
        // The user holding the other ctrl, or shift, still blocks.
        assert!(modifier_guard(&|vk| vk == 0xA2 || vk == 0xA3, &agent).is_err());
        assert!(modifier_guard(&|vk| vk == 0xA2 || vk == 0xA0, &agent).is_err());
    }

    const SCREEN: VirtualScreen = [0, 0, 1920, 1080];

    fn no_layout(_: char) -> Option<i16> {
        None
    }

    #[test]
    fn a_held_punctuation_key_goes_up_as_it_went_down_only_with_the_same_layout() {
        // win/input.rs keeps the layout a held key went down with and lets
        // it go with that one: another window's layout maps ';' elsewhere
        // (here 'Z', as on Dvorak) or to a shifted key, which is dropped.
        let us = |c: char| (c == ';').then_some(0x00BA);
        let other = |c: char| (c == ';').then_some(0x005A);
        let shifted = |c: char| (c == ';').then_some(0x01BC);
        let mut held = Held::default();
        let mut down = Vec::new();
        drive(
            &[PlannedEvent::KeyDown { key: ";".into() }],
            SCREEN,
            &us,
            &mut held,
            &mut |b| {
                down.extend_from_slice(b);
                b.len()
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        )
        .unwrap();
        let vk = |r: &[Record]| match r {
            [Record::Key { vk, .. }] => Some(*vk),
            _ => None,
        };
        assert_eq!(vk(&down), Some(0xBA));
        assert_eq!(vk(&release_records(&held, SCREEN, &us)), Some(0xBA));
        assert_eq!(
            vk(&release_records(&held, SCREEN, &other)),
            Some(0x5A),
            "another key goes up"
        );
        assert!(release_records(&held, SCREEN, &shifted).is_empty(), "no key goes up");
    }

    #[test]
    fn drive_tracks_holds_and_sleeps_between_batches() {
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut slept = Vec::new();
        let events = [
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::Sleep { ms: 5 },
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
        ];
        drive(
            &events,
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |ms| slept.push(ms),
            &mut |_, _| panic!("no typed text, so no typing pause"),
        )
        .unwrap();
        assert_eq!(sent.len(), 2, "split at the sleep");
        assert_eq!(slept, vec![5]);
        assert_eq!(held.names(), ["control", "mouse_left"]);
        // Release: button up, then ctrl up.
        let release = release_records(&held, SCREEN, &no_layout);
        assert_eq!(
            release,
            vec![
                Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 0,
                    flags: 0x0004
                },
                Record::Key {
                    vk: 0xA2,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                },
            ]
        );
    }

    #[test]
    fn typing_is_split_into_one_character_per_event() {
        let events = [
            PlannedEvent::KeyDown { key: "shift".into() },
            PlannedEvent::Unicode {
                text: "a😀\r\nb".into(),
            },
            PlannedEvent::Unicode { text: String::new() },
            PlannedEvent::Sleep { ms: 5 },
        ];
        let gap = PlannedEvent::Sleep { ms: TYPE_GAP_MS };
        let ch = |s: &str| PlannedEvent::Unicode { text: s.into() };
        let (paced, gaps) = pace_typing(&events);
        assert_eq!(
            gaps,
            [false, false, true, false, true, false, true, false, false],
            "only the pauses between characters are typing pauses, not the plan's own sleep"
        );
        assert_eq!(
            paced,
            vec![
                PlannedEvent::KeyDown { key: "shift".into() },
                ch("a"),
                gap.clone(),
                ch("😀"), // a surrogate pair stays one character
                gap.clone(),
                ch("\n"), // CR LF is one Return, as typed() sends it
                gap.clone(),
                ch("b"),
                PlannedEvent::Sleep { ms: 5 },
            ]
        );
    }

    #[test]
    fn drive_types_one_character_per_sendinput_call() {
        // Public #939: one SendInput burst of the whole text dropped and
        // repeated characters in Windows 11 Notepad.
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut paused = Vec::new();
        drive(
            &[PlannedEvent::Unicode {
                text: "hi😀\r\n".into(),
            }],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |_| panic!("typing pauses go through pause"),
            &mut |ms, _| {
                paused.push(ms);
                Ok(())
            },
        )
        .unwrap();
        let sizes: Vec<usize> = sent.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![2, 2, 4, 2], "h, i, the surrogate pair, one Return");
        assert_eq!(paused, vec![TYPE_GAP_MS; 3]);
        assert_eq!(
            sent[3],
            vec![
                Record::Key {
                    vk: VK_RETURN,
                    scan: 0,
                    flags: 0
                },
                Record::Key {
                    vk: VK_RETURN,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                },
            ]
        );
        assert!(held.is_empty());
    }

    #[test]
    fn a_stop_mid_line_ends_typing_within_one_pause_and_releases_held_keys() {
        // #939 review: Esc twice, a takeover or the brain's stop must not
        // wait for the whole line.
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let stop = std::cell::Cell::new(false);
        let mut pauses = 0;
        let r = drive(
            &[
                PlannedEvent::KeyDown { key: "shift".into() },
                PlannedEvent::Unicode { text: "abcdef".into() },
            ],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                if sent.len() == 2 {
                    stop.set(true); // the user presses Esc while 'b' goes out
                }
                b.len()
            },
            &mut |_| {},
            &mut |_, h| {
                pauses += 1;
                assert_eq!(h.names(), ["shift"], "the pause sees what the agent holds");
                if stop.get() {
                    Err("interrupted: user input while typing".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(r.unwrap_err(), "interrupted: user input while typing");
        assert_eq!(pauses, 2, "stopped at the first pause after the stop");
        assert_eq!(
            sent.len(),
            3,
            "shift + a, then b, then the release; c to f never go out"
        );
        assert_eq!(
            sent[2],
            vec![Record::Key {
                vk: 0xA0,
                scan: 0,
                flags: KEYEVENTF_KEYUP
            }],
            "shift is let go"
        );
        assert!(held.is_empty());
    }

    #[test]
    fn typing_watch_stops_on_input_modifiers_hooks_lost_and_window_changes() {
        use std::cell::Cell;
        let input = Cell::new(7u64);
        let modifier_down = Cell::new(false);
        let front = Cell::new(100isize);
        let target_windows = [100isize, 101];
        let user_input = || input.get();
        let modifiers = |_: &Held| {
            if modifier_down.get() {
                Err("bad_command: release Shift".to_string())
            } else {
                Ok(())
            }
        };
        let front_now = || front.get();
        let on_target = |w: isize| target_windows.contains(&w);
        let held = Held::default();
        let reset = || {
            input.set(7);
            modifier_down.set(false);
            front.set(100);
        };
        let watch = || TypingWatch::new(&user_input, &modifiers, &front_now, &on_target);

        let mut w = watch();
        assert!(w.check(&held).is_ok());
        assert!(w.check(&held).is_ok(), "nothing changed");
        input.set(8); // a key or button press, or a scroll, by the user
        assert!(w.check(&held).unwrap_err().starts_with("interrupted"));

        reset();
        let mut w = watch();
        input.set(u64::MAX); // the hooks are lost
        assert!(w.check(&held).unwrap_err().contains("hooks are lost"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        modifier_down.set(true);
        assert!(w.check(&held).unwrap_err().contains("Shift"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        front.set(200); // Private mode: the user switched to another app
        assert!(w.check(&held).unwrap_err().contains("no longer in front"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        front.set(101); // still the target app, but another of its windows
        assert!(w.check(&held).unwrap_err().contains("another window"));
    }

    #[test]
    fn a_target_change_mid_line_stops_typing_in_drive() {
        use std::cell::Cell;
        let front = Cell::new(1isize);
        let (user_input, modifiers) = (|| 0u64, |_: &Held| Ok(()));
        let front_now = || front.get();
        let on_target = |w: isize| w == 1;
        let mut watch = TypingWatch::new(&user_input, &modifiers, &front_now, &on_target);
        let mut held = Held::default();
        let mut typed = 0;
        let r = drive(
            &[PlannedEvent::Unicode { text: "hello".into() }],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                typed += 1;
                if typed == 3 {
                    front.set(2); // another app comes to the front after 'l'
                }
                b.len()
            },
            &mut |_| {},
            &mut |_, h| watch.check(h),
        );
        assert!(r.unwrap_err().starts_with("off_target_window"));
        assert_eq!(typed, 3, "h, e, l; the rest never goes to the other app");
    }

    #[test]
    fn the_longest_line_types_well_inside_the_brain_wait() {
        // The brain waits 30 s for a command's result. All the pauses of a
        // line of the longest length it sends stay within the budget.
        use freefall_client_core::lines::MAX_TYPE_CHARS;
        let total = |n: usize| -> u64 {
            let (paced, gaps) = pace_typing(&[PlannedEvent::Unicode { text: "a".repeat(n) }]);
            paced
                .iter()
                .zip(gaps)
                .filter_map(|(e, g)| match e {
                    PlannedEvent::Sleep { ms } if g => Some(*ms),
                    _ => None,
                })
                .sum()
        };
        assert!(total(MAX_TYPE_CHARS) <= TYPE_BUDGET_MS);
        const { assert!(TYPE_BUDGET_MS <= 15_000, "half the brain's 30 s wait, at most") };
        assert_eq!(type_gap_ms(MAX_TYPE_CHARS), 6);
        // Short lines keep the measured 15 ms; the gap only shrinks, never to 0.
        assert_eq!(type_gap_ms(2), TYPE_GAP_MS);
        assert_eq!(type_gap_ms(801), TYPE_GAP_MS);
        assert_eq!(type_gap_ms(802), 14);
        assert_eq!(type_gap_ms(1_000_000), 1);
        for n in [2, 100, 801, 802, 1500, MAX_TYPE_CHARS] {
            assert!(total(n) <= TYPE_BUDGET_MS, "{n} characters");
        }
    }

    #[test]
    fn a_cut_short_batch_releases_everything_held_and_the_half_typed_key() {
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "shift".into() }); // from an earlier post
        let events = [
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::Unicode { text: "ab".into() },
        ];
        let mut sent: Vec<Vec<Record>> = Vec::new();
        // Windows takes ctrl down and 'a' down, then blocks (3 of 5 records).
        let mut first = true;
        let r = drive(
            &events,
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                if std::mem::take(&mut first) { 2 } else { b.len() }
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        );
        assert!(r.unwrap_err().contains("released"));
        assert!(held.is_empty());
        let release = &sent[1];
        assert_eq!(
            release,
            &vec![
                Record::Key {
                    vk: 0,
                    scan: 'a' as u16,
                    flags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                },
                Record::Key {
                    vk: 0xA2,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                },
                Record::Key {
                    vk: 0xA0,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                },
            ],
            "the half-typed 'a', then ctrl and shift in reverse order"
        );
        // A batch with an unknown key is refused before anything is sent.
        let mut calls = 0;
        assert!(
            drive(
                &[PlannedEvent::KeyDown { key: "hyper".into() }],
                SCREEN,
                &no_layout,
                &mut held,
                &mut |_| {
                    calls += 1;
                    0
                },
                &mut |_| {},
                &mut |_, _| Ok(())
            )
            .is_err()
        );
        assert_eq!(calls, 0);
    }

    /// A button the agent holds (a drag) goes up where it went down when a typed
    /// line is stopped or Windows cuts a batch short, as for every other stop (#1655).
    #[test]
    fn a_stopped_line_lets_a_held_drag_go_where_it_began() {
        let drag = || {
            let mut held = Held::default();
            for e in [
                PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseMove { x: 500.0, y: 500.0 },
            ] {
                held.apply(&e);
            }
            held
        };
        let back_then_up = |sent: &[Vec<Record>]| {
            let release = sent.last().unwrap().clone();
            assert!(
                matches!(release.as_slice(), [Record::Mouse { flags: f, .. }, Record::Mouse { flags: 0x0004, .. }] if f & 0x0001 != 0),
                "{release:?}"
            );
        };
        let text = [PlannedEvent::Unicode { text: "ab".into() }];
        let (mut held, mut sent) = (drag(), Vec::new());
        let r = drive(
            &text,
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |_| {},
            &mut |_, _| Err("interrupted: user input while typing".into()),
        );
        assert!(r.is_err() && held.is_empty());
        back_then_up(&sent);
        let (mut held, mut sent, mut first) = (drag(), Vec::new(), true);
        let r = drive(
            &text,
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                if std::mem::take(&mut first) { 0 } else { b.len() }
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        );
        assert!(r.is_err() && held.is_empty());
        back_then_up(&sent);
    }

    #[test]
    fn scroll_commands_encode_signed_wheel_deltas() {
        use crate::background::{Msg, WM_MOUSEWHEEL, messages};
        use freefall_client_core::lines::parse;
        use freefall_client_core::plan::{Mapping, plan};

        let map = Mapping {
            region: [0.0, 0.0, 128.0, 96.0],
            frame: [128, 96],
        };
        let planned = |line: &str| plan(&parse(line).unwrap(), &map).unwrap();
        let encode = |line: &str| records(&planned(line), [0, 0, 128, 96]);
        let down = encode("scroll 64 48 0 360").unwrap();
        assert_eq!(
            down[1..],
            [Record::Mouse {
                dx: 0,
                dy: 0,
                data: -1080,
                flags: MOUSEEVENTF_WHEEL
            }]
        );
        assert_eq!(
            messages(&planned("scroll 64 48 0 360")).unwrap(),
            [Msg::Wheel {
                msg: WM_MOUSEWHEEL,
                x: 64.5,
                y: 48.5,
                delta: -1080
            }]
        );
        let diagonal = encode("scroll 64 48 80 -120").unwrap();
        assert_eq!(
            diagonal[1..],
            [
                Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 360,
                    flags: MOUSEEVENTF_WHEEL
                },
                Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 240,
                    flags: MOUSEEVENTF_HWHEEL
                },
            ]
        );
        assert!(encode("scroll 64 48 0 10939").is_ok());
        assert!(encode("scroll 64 48 0 10940").is_err());
    }

    #[test]
    fn key_names_the_brain_accepts_are_pressed_as_that_key() {
        use freefall_client_core::lines::{Line, parse};
        use freefall_client_core::plan::{Mapping, plan};

        let map = Mapping {
            region: [0.0, 0.0, 100.0, 100.0],
            frame: [100, 100],
        };
        const EXT: u32 = KEYEVENTF_EXTENDEDKEY;
        for (name, vk, extended) in [
            ("pgup", 0x21, EXT),
            ("page_up", 0x21, EXT),
            ("pgdn", 0x22, EXT),
            ("page_down", 0x22, EXT),
            ("del", 0x2E, EXT),
            ("bksp", 0x08, 0),
            ("ret", 0x0D, 0),
            ("spacebar", 0x20, 0),
            ("arrowleft", 0x25, EXT),
            ("arrowup", 0x26, EXT),
            ("arrowright", 0x27, EXT),
            ("arrowdown", 0x28, EXT),
            ("enter", 0x0D, 0),
            ("esc", 0x1B, 0),
            ("command", 0x5B, EXT),
            ("meta", 0x5B, EXT),
            ("super", 0x5B, EXT),
            ("win", 0x5B, EXT),
            ("alt", 0xA4, 0),
            ("opt", 0xA4, 0),
            ("ctrl", 0xA2, 0),
            ("ctl", 0xA2, 0),
            ("rightctrl", 0xA3, EXT),
            ("rightalt", 0xA5, EXT),
            ("rightwin", 0x5C, EXT),
            ("⌘", 0x5B, EXT),
            ("⌥", 0xA4, 0),
            ("⌃", 0xA2, 0),
            ("⇧", 0xA0, 0),
            ("↩", 0x0D, 0),
        ] {
            let events = plan(&parse(&format!("press {name}")).unwrap(), &map).unwrap();
            let key = |flags| Record::Key { vk, scan: 0, flags };
            assert_eq!(
                records(&events, [0, 0, 1920, 1080]),
                Ok(vec![key(extended), key(extended | KEYEVENTF_KEYUP)]),
                "press {name}"
            );
        }
        for (name, c) in [
            ("minus", '-'),
            ("plus", '+'),
            ("equal", '='),
            ("equals", '='),
            ("comma", ','),
            ("period", '.'),
            ("slash", '/'),
            ("backslash", '\\'),
            ("semicolon", ';'),
            ("quote", '\''),
            ("backtick", '`'),
            ("grave", '`'),
        ] {
            let Line::Press { keys } = parse(&format!("press {name}")).unwrap() else {
                panic!("press {name}")
            };
            assert_eq!(keys.len(), 1, "press {name}");
            assert_eq!(virtual_key(&keys[0]), Ok(Vk::NeedsLayout(c)), "press {name}");
        }
    }

    #[test]
    fn private_mode_drive_stays_on_the_target() {
        let on = |x: f64, _y: f64| x < 500.0; // the target's window covers x < 500
        let click = |x| {
            [
                PlannedEvent::MouseMove { x, y: 10.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        };
        assert!(require_on_target(&click(100.0), (900.0, 0.0), &on, true).is_ok());
        assert_eq!(
            require_on_target(&click(800.0), (100.0, 0.0), &on, true),
            Err("off_target_window".into())
        );
        // A press where the pointer already is: checked at the cursor.
        assert!(
            require_on_target(
                &[PlannedEvent::MouseDown { button: Button::Left }],
                (900.0, 0.0),
                &on,
                true
            )
            .is_err()
        );
        assert!(require_on_target(&[PlannedEvent::Scroll { dx: 0, dy: 1 }], (100.0, 0.0), &on, true).is_ok());
        // A drag that leaves the window is refused as a whole.
        let drag = [
            PlannedEvent::MouseMove { x: 100.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 700.0, y: 10.0 },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        assert!(require_on_target(&drag, (0.0, 0.0), &on, true).is_err());
        // Keys only while the target is in front; letting go always works.
        let typing = [PlannedEvent::Unicode { text: "hi".into() }];
        assert!(require_on_target(&typing, (0.0, 0.0), &on, false).is_err());
        assert!(
            require_on_target(
                &[
                    PlannedEvent::KeyUp { key: "control".into() },
                    PlannedEvent::MouseUp { button: Button::Left }
                ],
                (900.0, 0.0),
                &on,
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn uipi_guard_blocks_elevated_targets_but_never_releases_or_elevated_client() {
        let click_at = |x| {
            [
                PlannedEvent::MouseMove { x, y: 20.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        };
        let elev_at = |x: f64, _y: f64| (x >= 500.0).then(|| "Taskmgr.exe".to_string());
        let elev_fg_none = || None;
        let elev_fg_ps = || Some("powershell.exe".to_string());

        // Standard client clicking an elevated window is blocked with clear uipi: prefix.
        let err =
            require_not_elevated(&click_at(600.0), (100.0, 20.0), Some(false), &elev_at, &elev_fg_none).unwrap_err();
        assert!(err.starts_with("uipi:"));
        assert!(err.contains("Taskmgr.exe"));

        // Standard client clicking a normal window passes.
        assert!(require_not_elevated(&click_at(200.0), (100.0, 20.0), Some(false), &elev_at, &elev_fg_none).is_ok());

        // Plain pointer hover across an elevated window is allowed; dragging onto it is blocked.
        assert!(
            require_not_elevated(
                &[PlannedEvent::MouseMove { x: 600.0, y: 20.0 }],
                (100.0, 20.0),
                Some(false),
                &elev_at,
                &elev_fg_none
            )
            .is_ok()
        );
        let drag_into_admin = [
            PlannedEvent::MouseMove { x: 100.0, y: 20.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 650.0, y: 20.0 },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        assert!(
            require_not_elevated(&drag_into_admin, (50.0, 20.0), Some(false), &elev_at, &elev_fg_none)
                .unwrap_err()
                .starts_with("uipi:")
        );

        // Typing into an elevated foreground window is blocked.
        let typing = [PlannedEvent::Unicode { text: "dir".into() }];
        let kerr = require_not_elevated(&typing, (100.0, 20.0), Some(false), &elev_at, &elev_fg_ps).unwrap_err();
        assert!(kerr.starts_with("uipi:") && kerr.contains("powershell.exe"));

        // Releasing held keys/buttons is NEVER blocked even if foreground is elevated.
        assert!(
            require_not_elevated(
                &[
                    PlannedEvent::KeyUp { key: "control".into() },
                    PlannedEvent::MouseUp { button: Button::Left },
                ],
                (600.0, 20.0),
                Some(false),
                &elev_at,
                &elev_fg_ps
            )
            .is_ok()
        );

        // Elevated Freefall client can interact with elevated targets cleanly.
        assert!(require_not_elevated(&click_at(600.0), (100.0, 20.0), Some(true), &elev_at, &elev_fg_ps).is_ok());
        assert!(require_not_elevated(&typing, (600.0, 20.0), Some(true), &elev_at, &elev_fg_ps).is_ok());
    }

    #[test]
    fn unicode_newlines_and_tabs_emit_virtual_keys() {
        let got = records(
            &[PlannedEvent::Unicode {
                text: "a\r\nb\tc".into(),
            }],
            [0, 0, 1920, 1080],
        )
        .unwrap();
        let key = |vk, flags| Record::Key { vk, scan: 0, flags };
        let unit = |c: u8, flags| Record::Key {
            vk: 0,
            scan: c as u16,
            flags: KEYEVENTF_UNICODE | flags,
        };
        assert_eq!(
            got,
            vec![
                unit(b'a', 0),
                unit(b'a', KEYEVENTF_KEYUP),
                key(VK_RETURN, 0),
                key(VK_RETURN, KEYEVENTF_KEYUP),
                unit(b'b', 0),
                unit(b'b', KEYEVENTF_KEYUP),
                key(VK_TAB, 0),
                key(VK_TAB, KEYEVENTF_KEYUP),
                unit(b'c', 0),
                unit(b'c', KEYEVENTF_KEYUP),
            ]
        );
    }

    #[test]
    fn readback_target_selects_plain_typing_batches_only() {
        let empty = Held::default();
        assert_eq!(
            readback_target(
                &[PlannedEvent::Unicode {
                    text: "hello 1234".into()
                }],
                &empty
            )
            .as_deref(),
            Some("hello 1234")
        );
        assert_eq!(
            readback_target(
                &[
                    PlannedEvent::Unicode { text: "ab".into() },
                    PlannedEvent::Sleep { ms: 10 },
                    PlannedEvent::Unicode { text: "cd".into() },
                ],
                &empty
            )
            .as_deref(),
            Some("abcd")
        );
        // Empty, non-typing, mixed click+type, control keys and held modifiers skip readback.
        assert_eq!(readback_target(&[], &empty), None);
        assert_eq!(
            readback_target(&[PlannedEvent::Unicode { text: "".into() }], &empty),
            None
        );
        assert_eq!(
            readback_target(&[PlannedEvent::KeyDown { key: "a".into() }], &empty),
            None
        );
        assert_eq!(
            readback_target(
                &[
                    PlannedEvent::MouseMove { x: 1.0, y: 2.0 },
                    PlannedEvent::Unicode { text: "hi".into() },
                ],
                &empty
            ),
            None
        );
        for ctrl in ["hi\n", "a\r\nb", "a\tb", "x\x08"] {
            assert_eq!(
                readback_target(&[PlannedEvent::Unicode { text: ctrl.into() }], &empty),
                None,
                "control characters can submit or shift focus: {ctrl:?}"
            );
        }
        let mut holding = Held::default();
        holding.apply(&PlannedEvent::KeyDown { key: "control".into() });
        assert_eq!(
            readback_target(&[PlannedEvent::Unicode { text: "hi".into() }], &holding),
            None
        );
        assert_eq!(
            readback_target(
                &[PlannedEvent::Unicode {
                    text: "a".repeat(MAX_READBACK_CHARS + 1),
                }],
                &empty
            ),
            None
        );
        assert!(reads_back_control(control::EDIT));
        assert!(reads_back_control(control::COMBO_BOX));
        assert!(reads_back_control(control::DOCUMENT));
        assert!(!reads_back_control(control::BUTTON));
        assert!(!reads_back_control(control::WINDOW));
    }

    #[test]
    fn typed_text_arrived_matches_inserts_replacements_and_catches_corruption() {
        let snap = |text: &str, sel: Option<&str>| FieldSnapshot {
            text: text.into(),
            selection: sel.map(str::to_string),
        };
        // Empty, append, middle insert (including overlapping prefix/suffix), CJK and emoji.
        assert!(typed_text_arrived(&snap("", Some("")), "hello 1234", "hello 1234"));
        assert!(typed_text_arrived(&snap("X", Some("")), "Xhello 1234", "hello 1234"));
        assert!(typed_text_arrived(&snap("abcdef", Some("")), "abcXYZdef", "XYZ"));
        assert!(typed_text_arrived(&snap("ab", Some("")), "abab", "ba"));
        assert!(typed_text_arrived(&snap("你好", Some("")), "你😀好", "😀"));
        // RichEdit / multiline CR/CRLF normalization and trailing paragraph mark.
        assert!(typed_text_arrived(&snap("\r", Some("")), "abc\r", "abc"));
        assert!(typed_text_arrived(
            &snap("line1\r\nline2", Some("")),
            "line1\nline2abc",
            "abc"
        ));
        // Selection replacement (including replacing selected text with itself via Ctrl+A).
        assert!(typed_text_arrived(&snap("abcdef", Some("cd")), "abXYZef", "XYZ"));
        assert!(typed_text_arrived(&snap("old stuff", Some("old stuff")), "new", "new"));
        assert!(typed_text_arrived(&snap("hello", Some("hello")), "hello", "hello"));
        assert!(typed_text_arrived(&snap("ababa", Some("ab")), "abababa", "abab"));
        // Dropped text with empty selection is caught even when the field already holds it.
        assert!(!typed_text_arrived(&snap("hello", Some("")), "hello", "hello"));
        assert!(!typed_text_arrived(
            &snap("hello world", Some("")),
            "hello world",
            "hello"
        ));
        // Public #939 corruption cases: repeated, dropped or truncated characters fail.
        assert!(!typed_text_arrived(&snap("", Some("")), "hello 4444", "hello 1234"));
        assert!(!typed_text_arrived(&snap("X", Some("")), "Xhello 4444", "hello 1234"));
        assert!(!typed_text_arrived(&snap("hello", Some("")), "helloaab", "ab"));
        let expected_2000 = "0, 1, 2, 3, 4, 5, 6, 7, 8, 9, ".repeat(67);
        let dropped_1993 = format!("{}{}", &expected_2000[..207], &expected_2000[214..]);
        assert!(!typed_text_arrived(&snap("", Some("")), &dropped_1993, &expected_2000));
        // ValuePattern-only (selection unknown): insert and replace work, unchanged or corrupted fails.
        assert!(typed_text_arrived(&snap("", None), "hello", "hello"));
        assert!(typed_text_arrived(&snap("abcdef", None), "abXYZef", "XYZ"));
        assert!(typed_text_arrived(&snap("old stuff", None), "XYZ", "XYZ"));
        assert!(!typed_text_arrived(&snap("hello", None), "hello", "hello"));
        assert!(!typed_text_arrived(&snap("hello world", None), "hello world", "hello"));
        assert!(!typed_text_arrived(&snap("X", None), "Xhello 4444", "hello 1234"));
        assert!(!typed_text_arrived(&snap("hello", None), "helloaab", "ab"));
    }

    #[test]
    fn verify_typed_polls_until_settled_reports_missing_and_skips_unreadable() {
        let before = FieldSnapshot {
            text: "hi ".into(),
            selection: Some("".into()),
        };
        // Immediate arrival: zero sleeps.
        let mut sleeps = Vec::new();
        assert!(
            verify_typed(&before, "there", &mut || Some("hi there".into()), &mut |ms| sleeps
                .push(ms))
            .is_ok()
        );
        assert!(sleeps.is_empty());

        // App catches up on the third read: waits twice and succeeds.
        let mut reads = vec![Some("hi th".into()), Some("hi ther".into()), Some("hi there".into())].into_iter();
        let mut sleeps = Vec::new();
        assert!(
            verify_typed(&before, "there", &mut || reads.next().flatten(), &mut |ms| {
                sleeps.push(ms)
            })
            .is_ok()
        );
        assert_eq!(sleeps, vec![READBACK_STEP_MS, READBACK_STEP_MS]);

        // Never arrives: waits out the budget and fails without leaking field or typed text.
        let mut sleeps = Vec::new();
        let err = verify_typed(&before, "secret-token", &mut || Some("hi sec".into()), &mut |ms| {
            sleeps.push(ms)
        })
        .unwrap_err();
        assert_eq!(sleeps.iter().sum::<u64>(), READBACK_WAIT_MS);
        assert!(err.contains("did not arrive"), "{err}");
        assert!(
            !err.contains("secret-token") && !err.contains("hi "),
            "never leak text: {err}"
        );

        // Control disappears / focus shifts / becomes unreadable: skip instead of false-failing.
        let mut sleeps = Vec::new();
        assert!(verify_typed(&before, "there", &mut || None, &mut |ms| sleeps.push(ms)).is_ok());
        assert!(sleeps.is_empty());
    }

    #[test]
    fn verify_typed_and_readback_handle_multibyte_boundaries() {
        // Delayed readback where the character after the selection is 2-, 3-, or 4-byte UTF-8:
        // the unchanged first read must not slice mid-character, and the second read settles.
        for tail in ["é", "中", "😀"] {
            let unchanged = format!("a{tail}");
            let updated = format!("x{tail}");
            let before = FieldSnapshot {
                text: unchanged.clone(),
                selection: Some("a".into()),
            };
            let mut reads = vec![Some(unchanged.clone()), Some(updated)].into_iter();
            let mut sleeps = Vec::new();
            assert!(
                verify_typed(&before, "x", &mut || reads.next().flatten(), &mut |ms| sleeps.push(ms)).is_ok(),
                "delayed read with trailing {tail:?} should settle on second poll"
            );
            assert_eq!(sleeps, vec![READBACK_STEP_MS]);

            // Permanently unchanged text reaches the missing-text error without panicking.
            let mut sleeps = Vec::new();
            let err =
                verify_typed(&before, "x", &mut || Some(unchanged.clone()), &mut |ms| sleeps.push(ms)).unwrap_err();
            assert_eq!(sleeps.iter().sum::<u64>(), READBACK_WAIT_MS);
            assert!(err.contains("did not arrive"), "{err}");
            assert!(!err.contains(&unchanged), "never leak field text: {err}");
        }

        // Multibyte selection replaced by same-byte-length ASCII before another multibyte char.
        let before = FieldSnapshot {
            text: "é中".into(),
            selection: Some("é".into()),
        };
        let mut reads = vec![Some("é中".into()), Some("xy中".into())].into_iter();
        let mut sleeps = Vec::new();
        assert!(verify_typed(&before, "xy", &mut || reads.next().flatten(), &mut |ms| sleeps.push(ms)).is_ok());
        assert_eq!(sleeps, vec![READBACK_STEP_MS]);

        // A copy of `expected` appearing past `hi` (after a multibyte char) must be rejected.
        let before_with_tail = FieldSnapshot {
            text: "aéx".into(),
            selection: Some("a".into()),
        };
        assert!(!typed_text_arrived(&before_with_tail, "yéx", "x"));
        assert!(!typed_text_arrived(&before_with_tail, "aéx", "x"));
        assert!(typed_text_arrived(&before_with_tail, "xéx", "x"));

        // ValuePattern-only (`selection: None`) with multibyte boundary right after `hi`.
        let unknown_sel = FieldSnapshot {
            text: "abé".into(),
            selection: None,
        };
        assert!(!typed_text_arrived(&unknown_sel, "aé", "x"));

        // Exhaustive UTF-8 oracle check across ASCII and 2-/3-/4-byte characters.
        let oracle = |before: &FieldSnapshot, after: &str, expected: &str| -> bool {
            let b = normalize_newlines(&before.text);
            let a = normalize_newlines(after);
            let bounds: Vec<usize> = b
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(b.len()))
                .collect();
            match before.selection.as_deref() {
                Some(raw_sel) => {
                    let sel = normalize_newlines(raw_sel);
                    bounds.iter().any(|&i| {
                        b.get(i..i + sel.len()) == Some(sel.as_str())
                            && format!("{}{expected}{}", &b[..i], &b[i + sel.len()..]) == a
                    })
                }
                None => {
                    a != b
                        && bounds.iter().any(|&i| {
                            bounds
                                .iter()
                                .filter(|&&j| j >= i)
                                .any(|&j| format!("{}{expected}{}", &b[..i], &b[j..]) == a)
                        })
                }
            }
        };
        let texts = [
            "", "a", "x", "aé", "xé", "yé", "a中", "a😀", "é中", "xy中", "aéx", "abé",
        ];
        let sels: &[Option<&str>] = &[None, Some(""), Some("a"), Some("é"), Some("中"), Some("ab")];
        let expecteds = ["x", "xy", "é", "😀"];
        for &b in &texts {
            for &sel in sels {
                let snap = FieldSnapshot {
                    text: b.into(),
                    selection: sel.map(str::to_string),
                };
                for &a in &texts {
                    for &exp in &expecteds {
                        assert_eq!(
                            typed_text_arrived(&snap, a, exp),
                            oracle(&snap, a, exp),
                            "mismatch for before={b:?} sel={sel:?} after={a:?} expected={exp:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn glide_path_ends_exact_and_skips_short_moves() {
        let short = glide_path((100.0, 100.0), (105.0, 103.0), 1.0, true);
        assert_eq!(short, vec![(105.0, 103.0, 0)]);

        let pts = glide_path((100.0, 200.0), (700.0, 500.0), 1.0, true);
        assert!(pts.len() >= 8);
        assert_eq!(*pts.last().unwrap(), (700.0, 500.0, 0));
        assert!(pts[..pts.len() - 1].iter().all(|&(_, _, ms)| ms > 0));
        let mid = pts[pts.len() / 2];
        let straight_y = 200.0 + (mid.0 - 100.0) * (300.0 / 600.0);
        assert!((mid.1 - straight_y).abs() > 0.5, "curved glide should arc: {mid:?}");

        let drag = glide_path((100.0, 200.0), (700.0, 500.0), 1.0, false);
        let dmid = drag[drag.len() / 2];
        let dstraight_y = 200.0 + (dmid.0 - 100.0) * (300.0 / 600.0);
        assert!(
            (dmid.1 - dstraight_y).abs() < 1e-6,
            "drag glide must be straight-line: {dmid:?}"
        );

        let slow = glide_path((0.0, 0.0), (800.0, 0.0), 0.65, true);
        let fast = glide_path((0.0, 0.0), (800.0, 0.0), 1.6, true);
        assert!(fast.len() < slow.len());
    }

    #[test]
    fn expand_glide_filters_private_intermediates_and_aborts_cleanly_in_drive() {
        let click = [
            PlannedEvent::MouseMove { x: 500.0, y: 500.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        let (expanded, kinds) = expand_glide(&click, Some((100.0, 100.0)), false, GlideConfig::default(), &|x, _| {
            x >= 400.0
        });
        for e in &expanded {
            if let PlannedEvent::MouseMove { x, .. } = *e {
                assert!(x >= 400.0, "private mode must not emit off-target move x={x}");
            }
        }
        assert!(kinds.contains(&PauseKind::Glide));

        let screen = [0, 0, 1920, 1080];
        let drag = [
            PlannedEvent::MouseMove { x: 100.0, y: 100.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 600.0, y: 100.0 },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        let mut held = Held::default();
        let mut sent = Vec::<Vec<Record>>::new();
        let mut glide_steps = 0usize;
        let err = drive_with_glide(
            &drag,
            screen,
            &|_| None,
            &mut held,
            Some((100.0, 100.0)),
            GlideConfig::default(),
            &|_, _| true,
            &mut |recs| {
                sent.push(recs.to_vec());
                recs.len()
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
            &mut |_, _| {
                glide_steps += 1;
                if glide_steps == 2 {
                    Err("interrupted".into())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(err, "interrupted");
        assert!(held.is_empty(), "held button must be released when glide aborts");
        let last = sent.last().unwrap();
        assert!(
            last.iter()
                .any(|r| matches!(r, Record::Mouse { flags, .. } if flags & 0x0004 != 0)),
            "abort must emit left button up: {last:?}"
        );
    }
}
