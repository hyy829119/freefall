//! The Windows app's interface, OS-neutral: design tokens, the model, the
//! layouts as display lists, the session worker and the settings store.
//! Tested on any OS; `win::gui` draws and runs it on Windows.

pub mod aec;
pub mod app_notes;
pub mod brain;
pub mod choice;
pub mod companion;
pub mod disclosure;
pub mod doctor;
pub mod draw;
pub mod draw_board;
pub mod grounding_models;
pub mod history;
pub mod i18n;
pub mod keycheck;
pub mod local_actions;
pub mod memory;
pub mod model;
pub mod onboarding;
pub use crate::open_target;
pub mod popover;
pub mod settings;
pub mod speech_models;
pub mod store;
pub mod theme;
pub mod top_bar;
pub mod vocab;
pub mod worker;
