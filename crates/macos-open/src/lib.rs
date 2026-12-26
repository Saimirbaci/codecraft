//! Files opened with Code Craft from Finder ("Open With", a double-click when Code Craft is the
//! file's default app) and dropped on its Dock icon.
//!
//! macOS does not put those paths on the command line: Launch Services sends the app an
//! open-documents Apple event, which AppKit hands to the application delegate as
//! `application:openURLs:`. Two situations need it:
//!
//! - **A process that hands itself off** (the launcher, or an installed payload going through
//!   the launcher): [`collect_launch_documents`] runs AppKit just long enough to receive the
//!   launch event and returns its paths, which the caller passes on as ordinary arguments.
//! - **The running app** (winit owns the application delegate): [`listen`] teaches that delegate
//!   `application:openURLs:` and calls back with each batch of paths, at launch and later.
//!
//! Everything here is safe Rust except the Objective-C glue in `glue.rs` (macOS only), the one
//! module in the workspace allowed to use `unsafe` (see AGENTS.md). Elsewhere the functions are
//! no-ops, so callers need no `cfg`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod glue;

/// Most documents taken from one event (the same bound as `codecraft_handoff::MAX_TARGETS`).
pub const MAX_DOCUMENTS: usize = 256;

/// Longest URL accepted (a path is at most `PATH_MAX` = 1024 bytes, ×3 for percent-encoding).
const MAX_URL_LEN: usize = 16 * 1024;

/// Where [`listen`] delivers paths.
type Sink = Box<dyn Fn(Vec<PathBuf>) + Send>;
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Whether Launch Services started this process (Finder, the Dock, `open`): its parent is
/// launchd. Only then can an open-documents event be waiting, so only then is
/// [`collect_launch_documents`] worth its few milliseconds. Always false off macOS.
pub fn launched_by_launch_services() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::os::unix::process::parent_id() == 1
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// The documents this process was launched to open, for a process that is about to hand itself
/// to another one. Runs AppKit until it has finished launching (the open-documents event comes
/// first), at most `max_wait`. Call it on the main thread, once, and only in a process that will
/// not start a winit/eframe event loop afterwards: AppKit has then already finished launching.
/// Empty off macOS, off the main thread, or when nothing was opened.
pub fn collect_launch_documents(max_wait: Duration) -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        paths_from_urls(glue::collect_launch_urls(max_wait))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = max_wait;
        Vec::new()
    }
}

/// Call `on_open` (on the main thread) with the paths of every open-documents event this process
/// receives: the one it was launched with and each later "Open With" or Dock drop. Call it on the
/// main thread before the event loop starts (it hooks in as AppKit finishes launching). A second
/// call replaces the callback. False when it could not be installed (off macOS, off the main
/// thread).
pub fn listen(on_open: impl Fn(Vec<PathBuf>) + Send + 'static) -> bool {
    *SINK.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(on_open));
    #[cfg(target_os = "macos")]
    {
        glue::listen()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// A Launch Services start's arguments with the opened documents appended: what the process
/// hands on (to the launcher, a fresh launcher or the running instance), as if the paths had
/// been typed after `codecraft`. Drops the `-psn_…` process serial number old macOS versions
/// passed. The paths are absolute, so none can be mistaken for an option.
pub fn with_documents(args: impl IntoIterator<Item = OsString>, documents: Vec<PathBuf>) -> Vec<OsString> {
    let mut out: Vec<OsString> =
        args.into_iter().filter(|a| !a.to_str().is_some_and(|a| a.starts_with("-psn_"))).collect();
    out.extend(documents.into_iter().filter(|p| p.is_absolute()).map(PathBuf::into_os_string));
    out
}

/// Bring the app with process id `pid` to the front (after handing it Finder's files). Works
/// when this process is the active app, as one Launch Services just started is. False when it
/// was refused, there is no such app, or off macOS.
pub fn activate_app(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        glue::activate(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        false
    }
}

/// Hand URLs from an event to the [`listen`] callback.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn deliver(urls: Vec<String>) {
    let paths = paths_from_urls(urls);
    if paths.is_empty() {
        return;
    }
    let sink = SINK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(on_open) = sink.as_ref() {
        // Never unwind into AppKit.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_open(paths))).is_err() {
            log::warn!("the open-documents callback panicked");
        }
    }
}

/// The local paths among `urls`, in order, without duplicates, at most [`MAX_DOCUMENTS`].
pub fn paths_from_urls(urls: impl IntoIterator<Item = String>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for url in urls {
        if out.len() >= MAX_DOCUMENTS {
            break;
        }
        match file_url_to_path(&url) {
            Some(path) if !out.contains(&path) => out.push(path),
            Some(_) => {}
            None => log::info!(
                "ignoring opened URL that is not a local file: {}",
                url.chars().take(200).collect::<String>()
            ),
        }
    }
    out
}

/// The local path a `file:` URL names: `file:///Users/me/a%20b.csv` → `/Users/me/a b.csv`.
/// The host must be empty or `localhost`; the path is percent-decoded byte by byte (so it may
/// be any file name, not only UTF-8 on Unix) and a folder's trailing `/` is dropped. `None` for
/// other schemes, remote hosts, relative or empty paths, bad escapes and NUL bytes.
pub fn file_url_to_path(url: &str) -> Option<PathBuf> {
    if url.len() > MAX_URL_LEN {
        return None;
    }
    let scheme = url.get(..5)?;
    if !scheme.eq_ignore_ascii_case("file:") {
        return None;
    }
    let rest = url.get(5..)?;
    let path = match rest.strip_prefix("//") {
        Some(authority_and_path) => {
            let slash = authority_and_path.find('/')?;
            let (host, path) = authority_and_path.split_at(slash);
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            path
        }
        None => rest,
    };
    // A raw `?` or `#` starts the query or fragment (in a file name they are percent-encoded).
    let path = path.split(['?', '#']).next().unwrap_or_default();
    if !path.starts_with('/') {
        return None;
    }
    let mut bytes = percent_decode(path.as_bytes())?;
    if bytes.contains(&0) {
        return None;
    }
    while bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    bytes_to_path(bytes)
}

/// `%XX` escapes decoded; `None` for a `%` not followed by two hex digits.
fn percent_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while let Some(&b) = input.get(i) {
        if b == b'%' {
            let hi = hex(*input.get(i + 1)?)?;
            let lo = hex(*input.get(i + 2)?)?;
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    Some(out)
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(unix)]
fn bytes_to_path(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(not(unix))]
fn bytes_to_path(bytes: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

/// How long [`collect_launch_documents`] callers should wait at most: AppKit normally finishes
/// launching (after the open-documents event) within a few milliseconds.
pub const LAUNCH_EVENT_WAIT: Duration = Duration::from_millis(500);

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn p(url: &str) -> Option<PathBuf> {
        file_url_to_path(url)
    }

    #[test]
    fn plain_file_urls() {
        assert_eq!(p("file:///Users/me/data.csv"), Some(PathBuf::from("/Users/me/data.csv")));
        assert_eq!(p("file://localhost/tmp/a.rs"), Some(PathBuf::from("/tmp/a.rs")));
        assert_eq!(p("FILE://LocalHost/tmp/a.rs"), Some(PathBuf::from("/tmp/a.rs")));
        assert_eq!(p("file:/tmp/a.rs"), Some(PathBuf::from("/tmp/a.rs")), "no authority");
        assert_eq!(p("file:///"), Some(PathBuf::from("/")));
    }

    #[test]
    fn percent_encoding_is_decoded() {
        assert_eq!(p("file:///tmp/my%20data.csv"), Some(PathBuf::from("/tmp/my data.csv")));
        assert_eq!(p("file:///tmp/caf%C3%A9.txt"), Some(PathBuf::from("/tmp/café.txt")));
        assert_eq!(p("file:///tmp/caf%c3%a9.txt"), Some(PathBuf::from("/tmp/café.txt")), "lower-case hex");
        assert_eq!(p("file:///tmp/a%23b%3Fc%25d"), Some(PathBuf::from("/tmp/a#b?c%d")));
        // Already-decoded characters NSURL may leave as they are.
        assert_eq!(p("file:///tmp/r%C3%A9sum%C3%A9%20(1).docx"), Some(PathBuf::from("/tmp/résumé (1).docx")));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_survive() {
        use std::os::unix::ffi::OsStrExt;
        let path = p("file:///tmp/x%FFy").unwrap();
        assert_eq!(path.as_os_str().as_bytes(), b"/tmp/x\xffy");
    }

    #[test]
    fn folders_lose_the_trailing_slash() {
        assert_eq!(p("file:///Users/me/project/"), Some(PathBuf::from("/Users/me/project")));
        assert_eq!(p("file:///Users/me/project//"), Some(PathBuf::from("/Users/me/project")));
    }

    #[test]
    fn query_and_fragment_are_dropped() {
        assert_eq!(p("file:///tmp/a.csv?x=1"), Some(PathBuf::from("/tmp/a.csv")));
        assert_eq!(p("file:///tmp/a.csv#top"), Some(PathBuf::from("/tmp/a.csv")));
    }

    #[test]
    fn everything_else_is_rejected() {
        for url in [
            "",
            "file",
            "file:",
            "file://",
            "file://host",
            "file://server/share/a.csv",
            "file:relative/a.csv",
            "file:///tmp/bad%2",
            "file:///tmp/bad%zz",
            "file:///tmp/nul%00byte",
            "https://example.com/a.csv",
            "http:///tmp/a.csv",
            "x-codecraft:///tmp/a.csv",
            "/tmp/a.csv",
            "fil:///tmp",
            "ﬁle:///tmp/a",
        ] {
            assert_eq!(p(url), None, "{url:?}");
        }
        assert_eq!(p(&format!("file:///{}", "a".repeat(MAX_URL_LEN))), None, "too long");
    }

    #[test]
    fn batches_keep_order_drop_duplicates_and_non_files_and_are_bounded() {
        let urls = ["file:///b", "https://x/y", "file:///a", "file:///b/", "file:///c"].map(String::from);
        assert_eq!(paths_from_urls(urls), [Path::new("/b"), Path::new("/a"), Path::new("/c")]);
        let many = (0..MAX_DOCUMENTS + 10).map(|i| format!("file:///f{i}"));
        assert_eq!(paths_from_urls(many).len(), MAX_DOCUMENTS);
        assert!(paths_from_urls(Vec::new()).is_empty());
    }

    #[test]
    fn delivery_reaches_the_callback_and_survives_its_panic() {
        // `listen` from a test thread installs no AppKit hook (not the main thread), but the
        // callback is set, so `deliver` exercises the same path an event does.
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        listen(move |paths| {
            counter.fetch_add(paths.len(), Ordering::SeqCst);
        });
        deliver(vec!["file:///tmp/a".into(), "mailto:x@y".into(), "file:///tmp/b".into()]);
        deliver(vec!["https://only/remote".into()]);
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        listen(|_| panic!("callback bug"));
        deliver(vec!["file:///tmp/c".into()]);
        // Still usable after the panic (the lock was not poisoned for good).
        let counter = seen.clone();
        listen(move |paths| {
            counter.fetch_add(paths.len(), Ordering::SeqCst);
        });
        deliver(vec!["file:///tmp/d".into()]);
        assert_eq!(seen.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn documents_are_appended_to_the_arguments() {
        let os = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        let docs = vec![PathBuf::from("/tmp/a b.csv"), PathBuf::from("relative"), PathBuf::from("/tmp/dir")];
        assert_eq!(with_documents(os(&["-psn_0_12345"]), docs.clone()), os(&["/tmp/a b.csv", "/tmp/dir"]));
        assert_eq!(with_documents(os(&["-r", "/x"]), docs), os(&["-r", "/x", "/tmp/a b.csv", "/tmp/dir"]));
        assert_eq!(with_documents(os(&["/x"]), Vec::new()), os(&["/x"]));
    }

    #[test]
    fn off_the_main_thread_nothing_is_collected() {
        // Test threads are never the main thread: AppKit is not touched.
        assert!(collect_launch_documents(Duration::from_millis(10)).is_empty());
    }
}
