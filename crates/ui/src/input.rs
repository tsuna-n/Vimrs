//! Translation from `egui::Event` (keys, IME commits, dead keys) to `vimrs::modal::KeyEvent`.

use vimrs::modal::KeyEvent;

/// Translates `egui` input events from the current frame into platform-agnostic [`KeyEvent`]s,
/// preserving IME composition commits and dead-key characters.
#[must_use]
pub fn extract_key_events(events: &[egui::Event]) -> Vec<KeyEvent> {
    let _ = events;
    todo!("Phase 1 (UI): implement input::extract_key_events")
}
