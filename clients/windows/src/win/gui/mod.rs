//! The Windows app's windows: tray icon, command popover, companion.
//! Layout and state are OS-neutral (`crate::ui`); this draws and runs them.

mod app;
pub(crate) mod audio;
mod draw_overlay;
mod keys;
mod net;
mod render;
mod speech;
mod surface;
pub(crate) mod system;

pub use app::run;
