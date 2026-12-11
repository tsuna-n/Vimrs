//! Command-line and search history navigation.

/// Persistent in-session history ring for Ex commands (`:`) or searches (`/` / `?`).
#[derive(Clone, Debug, Default)]
pub struct History {
    entries: Vec<String>,
    cursor: Option<usize>,
    draft: String,
}

impl History {
    /// Creates an empty [`History`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a non-empty entry (deduplicating consecutive identical entries) and resets cursor.
    pub fn push(&mut self, entry: impl Into<String>) {
        let _ = (self, entry);
        todo!("Phase 1 (EX): implement History::push")
    }

    /// Moves backward to an older entry, saving `current_input` as the draft on first step.
    pub fn prev_entry(&mut self, current_input: &str) -> Option<&str> {
        let _ = (self, current_input);
        todo!("Phase 1 (EX): implement History::prev_entry")
    }

    /// Moves forward to a newer entry, returning the saved draft past the newest entry.
    pub fn next_entry(&mut self) -> Option<&str> {
        let _ = self;
        todo!("Phase 1 (EX): implement History::next_entry")
    }

    /// Resets navigation state when closing or submitting the prompt.
    pub fn reset_navigation(&mut self) {
        self.cursor = None;
        self.draft.clear();
    }

    /// Returns all stored entries from oldest to newest.
    #[must_use]
    pub fn entries(&self) -> &[String] {
        &self.entries
    }
}
