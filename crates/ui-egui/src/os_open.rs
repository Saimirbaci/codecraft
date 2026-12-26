//! Files the operating system asks this app to open (macOS: Finder "Open With", a double-click
//! when Code Craft is the default app, a drop on the Dock icon; see `codecraft_macos_open`).
//!
//! Each event becomes an [`OpenRequest`] like `codecraft <path>…` from a second command line,
//! so it goes through the same routing (`handoff::plan`): a file outside every open project
//! opens in the focused window, a folder in a new window.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, OnceLock};

use codecraft_handoff::{OpenRequest, Target};

/// Open requests from the operating system, waiting for the next frame.
pub(crate) struct OsOpen {
    rx: Receiver<OpenRequest>,
    /// Set once the window exists, to wake the event loop when an event arrives.
    ctx: Arc<OnceLock<egui::Context>>,
}

impl OsOpen {
    /// Start listening. Call before the event loop starts: the event an app is launched with
    /// arrives while it starts, before the first frame (it waits in the queue).
    pub(crate) fn listen() -> Self {
        let (tx, rx) = mpsc::channel();
        let ctx: Arc<OnceLock<egui::Context>> = Arc::new(OnceLock::new());
        let wake = ctx.clone();
        codecraft_macos_open::listen(move |paths| {
            log::info!("the system asks to open {} path(s)", paths.len());
            if tx.send(request(paths)).is_ok()
                && let Some(ctx) = wake.get()
            {
                ctx.request_repaint();
            }
        });
        Self { rx, ctx }
    }

    /// The window is up: later events repaint it.
    pub(crate) fn attach(&self, ctx: egui::Context) {
        let _ = self.ctx.set(ctx);
    }

    /// The requests received since the last call.
    pub(crate) fn drain(&self) -> impl Iterator<Item = OpenRequest> + '_ {
        self.rx.try_iter()
    }
}

/// One event's paths as an open request (new windows for folders, as a plain `codecraft`).
pub(crate) fn request(paths: Vec<PathBuf>) -> OpenRequest {
    OpenRequest {
        targets: paths
            .into_iter()
            .take(codecraft_handoff::MAX_TARGETS)
            .map(|path| Target { path, line: None, column: None })
            .collect(),
        reuse_window: false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn paths_become_a_plain_open_request() {
        let r = request(vec![PathBuf::from("/tmp/data.csv"), PathBuf::from("/tmp/project")]);
        assert!(!r.reuse_window);
        assert_eq!(r.targets.len(), 2);
        assert_eq!(r.targets[0], Target { path: PathBuf::from("/tmp/data.csv"), line: None, column: None });
        let many = (0..codecraft_handoff::MAX_TARGETS + 5).map(|i| PathBuf::from(format!("/f{i}"))).collect();
        assert_eq!(request(many).targets.len(), codecraft_handoff::MAX_TARGETS);
    }

    #[test]
    fn queued_requests_are_drained_in_order() {
        // Off the main thread nothing is hooked into AppKit; feed the channel directly.
        let (tx, rx) = mpsc::channel();
        let os = OsOpen { rx, ctx: Arc::new(OnceLock::new()) };
        tx.send(request(vec![PathBuf::from("/a")])).unwrap();
        tx.send(request(vec![PathBuf::from("/b")])).unwrap();
        let got: Vec<_> = os.drain().map(|r| r.targets[0].path.clone()).collect();
        assert_eq!(got, [PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(os.drain().count(), 0);
        os.attach(egui::Context::default());
        os.attach(egui::Context::default());
    }
}
