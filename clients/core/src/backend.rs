//! The OS seams. Each client implements these for its platform; `fakes`
//! implements them for tests on any OS.

use std::time::Instant;

use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, DisplayInfo, Mode, Point};

/// One encoded frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The process the pixels came from: Some(binding) for a Private-mode
    /// frame built only from that process's windows, None for full screen.
    pub owner: Option<TargetBinding>,
    /// Monotonic instant when the backend acquired these pixels (for buffered
    /// streams such as Windows.Graphics.Capture, DXGI Desktop Duplication, and
    /// Wayland PipeWire). `None` for synchronous grabs, where the session uses
    /// the instant right before `grab()` (#1733).
    pub captured_at: Option<Instant>,
}

pub trait Capture {
    /// Re-read the display layout before bounds are used for a frame
    /// (#748). Default: no-op for backends that already read live
    /// coordinates (X11) or cannot change (portal snapshots). The session
    /// calls this at the top of every capture cycle.
    fn refresh(&mut self) {}
    fn displays(&self) -> Vec<DisplayInfo>;
    /// `[x, y, w, h]` of a display in global points.
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]>;
    /// Top-level windows with their owning process (for Private mode).
    fn windows(&self) -> Vec<WindowInfo>;
    /// Capture what `plan` allows: its region, masked to `plan.keep` when set.
    /// Windows: Windows.Graphics.Capture (per window in Private mode).
    /// Linux: X11 per-window capture, or the ScreenCast portal on Wayland.
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

pub trait Accessibility {
    /// From now on give up waiting for another program as soon as the user
    /// presses Esc twice or, with `takeover`, uses the mouse or keyboard. The
    /// session says this before a round of calls. See [`crate::offthread`].
    fn watch(&mut self, _takeover: bool) {}
    /// The bound target's accessibility tree, rects in pixels of the frame
    /// that shows `region` at `frame` size. Reads only that process.
    /// Windows: UI Automation. Linux: AT-SPI.
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String>;
    /// Act on an element without the pointer (invoke, focus, set value).
    /// Returns the `observed.via` value: ax-press, ax-focus, ax-insert, ax-value.
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String>;
    /// The element with keyboard focus when it belongs to the bound target:
    /// what Space or Return would press. None when nothing of the target has
    /// focus or the backend cannot tell. Reads only that process.
    fn focus(&mut self, _target: TargetBinding) -> Option<Focus> {
        None
    }
    /// Password fields on screen now, `[x, y, w, h]` in global points, to
    /// black out of the next frame: their bounds only, never a value.
    /// `target` is the bound app in Private mode, None for full screen.
    /// Err holds the frame (nothing is sent): the backend could not tell
    /// whether the focused element is a password field. Default: none,
    /// for a backend that does not mask.
    fn secure_fields(&mut self, _target: Option<TargetBinding>) -> Result<Vec<[f64; 4]>, String> {
        Ok(Vec::new())
    }
}

/// The focused element as `client.state` reports it (`ax_focus`): its role,
/// its name and the title and text of the dialog around it ("" without one).
/// Never a field's value.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Focus {
    pub role: String,
    pub title: String,
    pub context: String,
}

/// Result of [`Input::open`], copied into the command's `observed` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenOutcome {
    /// `observed.via` (for example `"shell"` or `"noop"`).
    pub via: &'static str,
    /// `observed.open`: `"app"`, `"folder"`, `"url"`, or `"draft"`, when known.
    pub kind: Option<&'static str>,
    /// `observed.opened_app`: Drive-mode display name of the opened app only.
    pub opened_app: Option<String>,
}

/// What a typed text line's read-back told (`observed.verified`, public #3454).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedCheck {
    /// A fresh read of the target control shows the typed text.
    Verified,
    /// The text went out, but nothing showed that it arrived; the reason is
    /// `observed.unverified` (a short code, never field or typed text).
    Unverified(&'static str),
}

pub trait Input {
    /// `input_backend` in session.create.
    fn name(&self) -> &'static str;
    /// The read-back of the text the last `post` typed: `None` when it typed
    /// none, when the target is a password field (never read), or when this
    /// backend does not read typed text back. Taken once per post.
    fn take_typed_check(&mut self) -> Option<TypedCheck> {
        None
    }
    /// Post events. Background mode delivers to `target` only (no pointer
    /// takeover); drive mode posts system input. Returns `observed.via`.
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String>;
    /// Keys and buttons the agent holds down now (`plan::Held::names`). A
    /// backend that posts system input tracks them, leaves them out of its
    /// "user holds a modifier" check, and lets go of them in `release_all`.
    fn held(&self) -> Vec<String> {
        Vec::new()
    }
    /// Where the pointer is, in global points. None when the backend cannot
    /// tell; the session then sends no `client.state`.
    fn pointer(&self) -> Option<Point> {
        None
    }
    /// Let go of everything the agent holds; returns what was released. The
    /// session calls it on Esc twice, user takeover, a failed post, `release
    /// all` and exit. A backend whose post fails part way through also
    /// releases before returning the error.
    fn release_all(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Let go as a stop does (Esc twice, takeover, a failed post, exit): a
    /// held mouse button first goes back to where it went down
    /// (`Held::let_go_events`), so the control it was dragged onto does not
    /// fire. Backends that hold a button override it.
    fn let_go(&mut self) -> Result<Vec<String>, String> {
        self.release_all()
    }
    /// Frame `seq` went out in full-screen Drive mode, where pointer input
    /// goes to whatever window is under the point. A backend that checks
    /// pointer lines against their frame (`check_frame`) remembers the
    /// windows and controls on screen now; it may forget frames before
    /// `oldest_kept`, which the session no longer maps.
    fn frame_sent(&mut self, _seq: u32, _oldest_kept: u32) {}
    /// Full-screen Drive mode, before a pointer line planned on frame `seq`
    /// is posted: `Err("stale_target")` when the window or control under one
    /// of its points is not the one that was there when `seq` went out, or
    /// when that is unknown. Nothing is posted then; the brain waits for a
    /// newer frame and plans again. Default: no check.
    fn check_frame(&mut self, _seq: u32, _events: &[PlannedEvent]) -> Result<(), String> {
        Ok(())
    }
    /// Open or focus an app, folder, or validated link (`open "Notepad"`).
    /// `private_target` is `Some` in Private mode (fail closed: never leave
    /// that app); Background mode must not steal foreground focus.
    fn open(
        &mut self,
        _target: &str,
        _mode: Mode,
        _private_target: Option<TargetBinding>,
    ) -> Result<OpenOutcome, String> {
        Err("bad_command: this client cannot open apps or folders yet".into())
    }
    /// Copy a base64-encoded PNG image to the system clipboard (`copy X Y W H`).
    fn copy_png(&mut self, _png_b64: &str) -> Result<&'static str, String> {
        Err("bad_command: this client cannot copy images yet".into())
    }
}

/// Every OS seam a client needs, boxed so the session is OS-neutral.
pub struct Backends {
    pub capture: Box<dyn Capture>,
    pub ax: Box<dyn Accessibility>,
    pub input: Box<dyn Input>,
    pub probe: Box<dyn ProcessProbe>,
}
