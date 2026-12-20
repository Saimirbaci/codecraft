//! Integration tests of `ui-egui`, compiled as one test program: each file under `tests/it/` is a
//! module (one link instead of one per file saves gigabytes of build output and minutes of
//! linking). Run one file's tests with `cargo test -p <crate> --test it <module>::`.
#![allow(
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unreachable,
    clippy::indexing_slicing
)]

mod about_ui;
mod agent_composer_ui;
mod agent_connect_ui;
mod agent_history_sr_ui;
mod agent_sessions_ui;
mod agent_ui;
mod analysis_editor_ui;
mod analysis_live_ui;
mod appearance_ui;
mod database_dx_ui;
mod database_editor_ui;
mod database_schema_ui;
mod database_tx_ui;
mod database_ui;
mod debug_sessions_ui;
mod ed_ui;
mod editing_ui;
mod feedback_ui;
mod followups_ui;
mod glyphs;
mod hot_exit_ui;
mod http_ui;
mod inspect_ca_ui;
mod inspections_ui;
mod misc_ui;
mod notebook_ui;
mod pane_grid_ui;
mod picore_ui;
mod profiler_pp_ui;
mod profiler_ui;
mod project_windows_ui;
mod python_ui;
mod qa_gallery_m15_ui;
mod qa_gallery_ui;
mod qa_layout_m15_ui;
mod qa_layout_ui;
mod rc_ui;
mod redis_ui;
mod refactor_ui;
mod remote_targets_ui;
mod remote_ui;
mod rendering_ui;
mod resize_ui;
mod rust_ui;
mod selfupdate_ui;
mod session_restore_ui;
mod settings_st_ui;
mod settings_ui;
mod spec_draft_ui;
mod spec_ui;
mod split_ui;
mod terminal_ui;
mod testing_ui;
mod ui_smoke;
mod vcs_changes_ui;
mod vcs_ui;
