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
        let entry = entry.into();
        if !entry.is_empty() && self.entries.last().map(String::as_str) != Some(entry.as_str()) {
            self.entries.push(entry);
        }
        self.reset_navigation();
    }

    /// Moves backward to an older entry, saving `current_input` as the draft on first step.
    pub fn prev_entry(&mut self, current_input: &str) -> Option<&str> {
        if self.entries.is_empty() {
            return None;
        }
        let next_idx = match self.cursor {
            None => {
                self.draft.clear();
                self.draft.push_str(current_input);
                self.entries.len() - 1
            }
            Some(0) => return None,
            Some(idx) => idx.saturating_sub(1).min(self.entries.len() - 1),
        };
        self.cursor = Some(next_idx);
        self.entries.get(next_idx).map(String::as_str)
    }

    /// Moves forward to a newer entry, returning the saved draft past the newest entry.
    pub fn next_entry(&mut self) -> Option<&str> {
        let idx = self.cursor?;
        if idx + 1 < self.entries.len() {
            let next_idx = idx + 1;
            self.cursor = Some(next_idx);
            self.entries.get(next_idx).map(String::as_str)
        } else {
            self.cursor = None;
            Some(self.draft.as_str())
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_history_navigation_returns_none() {
        let mut h = History::new();
        assert_eq!(h.prev_entry("draft"), None);
        assert_eq!(h.next_entry(), None);
        assert!(h.entries().is_empty());
    }

    #[test]
    fn push_ignores_empty_and_deduplicates_consecutive() {
        let mut h = History::new();
        h.push("");
        assert!(h.entries().is_empty());

        h.push("w");
        h.push("w");
        h.push("q");
        h.push("w");
        assert_eq!(h.entries(), &["w", "q", "w"]);
    }

    #[test]
    fn prev_and_next_preserve_draft() {
        let mut h = History::new();
        h.push("first");
        h.push("second");
        h.push("third");

        assert_eq!(h.next_entry(), None);
        assert_eq!(h.prev_entry("in-progress"), Some("third"));
        assert_eq!(h.prev_entry("third"), Some("second"));
        assert_eq!(h.prev_entry("second"), Some("first"));
        assert_eq!(h.prev_entry("first"), None);

        assert_eq!(h.next_entry(), Some("second"));
        assert_eq!(h.next_entry(), Some("third"));
        assert_eq!(h.next_entry(), Some("in-progress"));
        assert_eq!(h.next_entry(), None);

        // Starting a fresh navigation saves the new draft.
        assert_eq!(h.prev_entry("another-draft"), Some("third"));
        assert_eq!(h.next_entry(), Some("another-draft"));
    }

    #[test]
    fn push_resets_navigation_cursor() {
        let mut h = History::new();
        h.push("a");
        h.push("b");
        assert_eq!(h.prev_entry("draft"), Some("b"));
        h.push("c");
        assert_eq!(h.next_entry(), None);
        assert_eq!(h.prev_entry("new"), Some("c"));
    }
}
