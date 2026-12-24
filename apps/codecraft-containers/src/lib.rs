//! Code Craft Containers: a native monitor for container engines (the CodeCraft engine, OrbStack,
//! Docker Desktop, Colima, Podman…) over the Docker Engine API.
//!
//! Layout: [`backend`] does all I/O on worker threads and reports through a channel; [`app`] is the
//! egui UI that drains it every frame and never blocks; [`model`], [`logs`] and [`migrate`] are the
//! pure view-model logic. The UI repaints only on data or input, plus once a second while live
//! stats stream for containers on screen.

pub mod app;
pub mod args;
pub mod backend;
pub mod logs;
pub mod migrate;
pub mod model;

pub use app::MonitorApp;
pub use args::Args;

/// The window title.
pub const TITLE: &str = "Code Craft Containers";

#[cfg(test)]
pub(crate) mod test_support {
    #[cfg(unix)]
    pub fn make_executable(p: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755));
    }
}
