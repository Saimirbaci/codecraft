//! Web panes end to end against a local server: open, read, follow numbered links, back and
//! forward from the cache, ad blocking, and closing.
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_engine::workspace::panes::PaneView;

/// Serves two pages and counts requests.
fn serve() -> (String, Arc<Mutex<usize>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let hits = Arc::new(Mutex::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *counter.lock().unwrap() += 1;
            let body = if req.starts_with("GET /second") {
                "<title>Second</title><main><h1>Second page</h1><p>Back to <a href='/'>the start</a>.</p></main>".to_string()
            } else {
                "<title>Start</title><body><main><h1>Start</h1><p>Go to <a href='/second'>the second page</a>.</p>\
                 <div class='ad-banner'>BUY THINGS</div><a href='https://ad.doubleclick.net/x'>sponsored</a></main></body>"
                    .to_string()
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, hits)
}

fn settle(s: &mut Session) {
    let start = Instant::now();
    s.pump();
    while s.web.loading() {
        assert!(start.elapsed() < crate::patience(Duration::from_secs(20)), "page did not load");
        std::thread::sleep(Duration::from_millis(10));
        s.pump();
    }
}

#[test]
fn a_web_pane_reads_follows_links_and_goes_back_from_the_cache() {
    let (base, hits) = serve();
    let home = tempfile::tempdir().unwrap();
    let mut s = Session::new();
    s.isolate_home(home.path());
    std::fs::write(home.path().join("web-filters.txt"), "##.never-used\n").unwrap();

    let r = s.execute("web.open", &json!({ "url": format!("{base}/") })).unwrap();
    let page = r["page"].as_u64().unwrap();
    assert!(s.panes.mode, "a web pane turns Terminal Mode on");
    assert!(matches!(s.panes.layout.focused().unwrap().view, PaneView::Web { page: p } if p == page));
    settle(&mut s);
    let read = s.execute("web.read", &Value::Null).unwrap();
    assert_eq!(read["title"], "Start");
    let md = read["markdown"].as_str().unwrap();
    assert!(md.contains("# Start") && md.contains("the second page"), "{md}");
    assert!(!md.contains("BUY THINGS") && !md.contains("doubleclick"), "ads are dropped: {md}");
    assert_eq!(read["blocked"], 2);

    s.execute("web.followLink", &json!({ "link": 1 })).unwrap();
    settle(&mut s);
    assert_eq!(s.execute("web.read", &Value::Null).unwrap()["title"], "Second");
    let before = *hits.lock().unwrap();
    s.execute("web.back", &Value::Null).unwrap();
    s.pump();
    assert!(!s.web.loading(), "back comes from the cache");
    assert_eq!(s.execute("web.read", &Value::Null).unwrap()["title"], "Start");
    s.execute("web.forward", &Value::Null).unwrap();
    s.pump();
    assert_eq!(s.execute("web.read", &Value::Null).unwrap()["title"], "Second");
    assert_eq!(*hits.lock().unwrap(), before, "no new requests");
    s.execute("web.reload", &Value::Null).unwrap();
    settle(&mut s);
    assert_eq!(*hits.lock().unwrap(), before + 1, "reload fetches again");
    assert!(s.execute("web.followLink", &json!({ "link": 99 })).is_err());

    // Blocking off: the ad comes back.
    s.execute("web.toggleBlocking", &json!({ "enabled": false })).unwrap();
    s.execute("web.navigate", &json!({ "url": format!("{base}/?fresh") })).unwrap();
    settle(&mut s);
    assert!(s.execute("web.read", &Value::Null).unwrap()["markdown"].as_str().unwrap().contains("BUY THINGS"));

    s.execute("web.openExternal", &Value::Null).unwrap();
    assert!(s.effects.iter().any(|e| matches!(e, codecraft_engine::Effect::OpenUrl(u) if u.contains("fresh"))));

    // A second pane from a link; then closing both leaves Terminal Mode.
    let second = s.execute("web.open", &json!({ "url": "rust ownership" })).unwrap();
    let url = s.web.page(second["page"].as_u64().unwrap()).unwrap().url.clone();
    assert!(url.starts_with("https://html.duckduckgo.com/html/?q=rust+ownership"), "{url}");
    assert_eq!(s.panes.layout.len(), 2);
    s.execute("pane.close", &Value::Null).unwrap();
    s.execute("pane.close", &Value::Null).unwrap();
    assert!(!s.panes.mode);
    assert!(s.web.pages.is_empty());
}

#[test]
fn an_empty_web_pane_waits_for_an_address_and_errors_are_shown() {
    let home = tempfile::tempdir().unwrap();
    let mut s = Session::new();
    s.isolate_home(home.path());
    let page = s.execute("web.open", &Value::Null).unwrap()["page"].as_u64().unwrap();
    assert!(s.web.page(page).unwrap().focus_address);
    assert!(s.execute("web.navigate", &json!({ "url": "" })).is_err());
    // A port nobody listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    s.execute("web.navigate", &json!({ "url": format!("http://127.0.0.1:{port}/") })).unwrap();
    settle(&mut s);
    assert!(s.web.page(page).unwrap().error.is_some());
}
