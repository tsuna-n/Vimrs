//! Headless end-to-end integration tests for [`vimrs::Editor`].
//!
//! Every test drives [`vimrs::Editor`] purely through [`vimrs::Editor::handle_key`] and
//! [`vimrs::Editor::handle_keys`] with **zero** `egui` or display-server dependencies.

mod integration {
    pub mod editing;
    pub mod files_and_options;
    pub mod helpers;
    pub mod scrolling;
    pub mod search_and_sub;
    pub mod splits_and_buffers;
    pub mod unicode;
    pub mod visual_registers_marks;
}
