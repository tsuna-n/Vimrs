//! Local buffer marks (`a..=z`).

use std::collections::BTreeMap;

use crate::position::Position;
use crate::transaction::Edit;
use crate::CoreError;

/// A single named mark inside a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mark {
    /// Stored grapheme position of the mark.
    pub pos: Position,
}

/// Collection of local marks (`'a'..='z'`) belonging to a [`crate::Buffer`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    entries: BTreeMap<char, Mark>,
}

impl Marks {
    /// Creates an empty mark table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets local mark `name` (`'a'..='z'`) to `pos`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidMarkName`] if `name` is not in `'a'..='z'`.
    pub fn set(&mut self, name: char, pos: Position) -> Result<(), CoreError> {
        let _ = (self, name, pos);
        todo!("Phase 1 (CORE): implement Marks::set")
    }

    /// Retrieves the position of local mark `name`, if set.
    #[must_use]
    pub fn get(&self, name: char) -> Option<Position> {
        let _ = (self, name);
        todo!("Phase 1 (CORE): implement Marks::get")
    }

    /// Removes local mark `name` if present.
    pub fn remove(&mut self, name: char) -> Option<Position> {
        let _ = (self, name);
        todo!("Phase 1 (CORE): implement Marks::remove")
    }

    /// Adjusts all stored mark positions after an [`Edit`] is applied to the buffer.
    pub fn adjust_for_edit(&mut self, edit: &Edit) {
        let _ = (self, edit);
        todo!("Phase 1 (CORE): implement Marks::adjust_for_edit")
    }

    /// Iterates over all stored `(name, Mark)` pairs in sorted order.
    pub fn iter(&self) -> impl Iterator<Item = (char, Mark)> + '_ {
        self.entries.iter().map(|(&k, &v)| (k, v))
    }
}
