//! Web panes for CodeCraft: pages are fetched (no cookies, no JavaScript), parsed with a small
//! forgiving HTML parser ([`html`]), reduced to their readable content ([`reader`]) and cleaned
//! of ads and trackers ([`block`]). A page costs its text, not a browser engine.

pub mod block;
pub mod html;
pub mod reader;

use std::io::Read;
use std::time::Duration;

pub use block::Blocker;
pub use reader::{Block, Page, Span, SpanStyle};
pub use url::Url;

/// Pages larger than this are cut off.
pub const MAX_BYTES: u64 = 8 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);
const USER_AGENT: &str = concat!("Mozilla/5.0 (compatible; CodeCraft/", env!("CARGO_PKG_VERSION"), "; text reader)");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a web address: {0}")]
    BadUrl(String),
    #[error("{0}")]
    Fetch(String),
    #[error("{url} is {kind}, not a page; open it in your browser (⇧⌘O)")]
    NotAPage { url: String, kind: String },
}

/// What the address bar means: a URL (scheme optional) or a web search.
pub fn address(input: &str) -> Result<Url, Error> {
    let input = input.trim();
    if input.is_empty() {
        return Err(Error::BadUrl(String::new()));
    }
    if input.starts_with('/') {
        return Url::from_file_path(input).map_err(|_| Error::BadUrl(input.into()));
    }
    let has_scheme = ["http://", "https://", "file://"].iter().any(|s| input.to_ascii_lowercase().starts_with(s));
    let looks_like_host = !input.contains(char::is_whitespace)
        && (input.contains('.') || input.starts_with("localhost"))
        && !input.starts_with('.')
        && !input.ends_with('.');
    if has_scheme {
        return Url::parse(input).map_err(|_| Error::BadUrl(input.into()));
    }
    if looks_like_host && let Ok(url) = Url::parse(&format!("https://{input}")) {
        return Ok(url);
    }
    search(input)
}

/// A web search (DuckDuckGo's script-free HTML results).
pub fn search(query: &str) -> Result<Url, Error> {
    let q: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    Url::parse(&format!("https://html.duckduckgo.com/html/?q={q}")).map_err(|_| Error::BadUrl(query.into()))
}

/// Fetch and read a page. Blocking: call it on a worker.
pub fn load(url: &Url, blocker: &Blocker) -> Result<Page, Error> {
    if url.scheme() == "file" {
        let path = url.to_file_path().map_err(|_| Error::BadUrl(url.to_string()))?;
        let path = if path.is_dir() { path.join("index.html") } else { path };
        let mut bytes = Vec::new();
        std::fs::File::open(&path)
            .and_then(|f| f.take(MAX_BYTES).read_to_end(&mut bytes))
            .map_err(|e| Error::Fetch(format!("{}: {e}", path.display())))?;
        let text = String::from_utf8_lossy(&bytes);
        let html = matches!(path.extension().and_then(|e| e.to_str()), Some("html" | "htm" | "xhtml"));
        return Ok(if html { reader::read(&html::parse(&text), url, blocker) } else { reader::read_text(&text, url) });
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::BadUrl(url.to_string()));
    }
    if blocker.blocks_url(url) {
        return Err(Error::Fetch(format!("{} is on the ad and tracker block list", url.host_str().unwrap_or(""))));
    }
    let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).redirects(8).user_agent(USER_AGENT).build();
    let resp = agent
        .request_url("GET", url)
        .set("Accept", "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5")
        .set("Accept-Language", "en")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, r) => Error::Fetch(format!("{} answered {code} {}", r.get_url(), r.status_text())),
            ureq::Error::Transport(t) => Error::Fetch(t.to_string()),
        })?;
    let final_url = Url::parse(resp.get_url()).unwrap_or_else(|_| url.clone());
    let kind = resp.content_type().to_ascii_lowercase();
    let mut bytes = Vec::new();
    resp.into_reader().take(MAX_BYTES).read_to_end(&mut bytes).map_err(|e| Error::Fetch(e.to_string()))?;
    let text = String::from_utf8_lossy(&bytes);
    if kind.contains("html") || kind.is_empty() && text.trim_start().starts_with('<') {
        Ok(reader::read(&html::parse(&text), &final_url, blocker))
    } else if kind.starts_with("text/") || kind.contains("json") || kind.contains("xml") || kind.contains("javascript") {
        Ok(reader::read_text(&text, &final_url))
    } else {
        Err(Error::NotAPage { url: final_url.to_string(), kind })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_bar_takes_urls_hosts_paths_and_searches() {
        assert_eq!(address("https://docs.rs/serde").unwrap().as_str(), "https://docs.rs/serde");
        assert_eq!(address("docs.rs/serde").unwrap().as_str(), "https://docs.rs/serde");
        assert_eq!(address("localhost:8080/x").unwrap().as_str(), "https://localhost:8080/x");
        assert_eq!(address("/tmp/a b.html").unwrap().scheme(), "file");
        let s = address("rust borrow checker").unwrap();
        assert_eq!(s.host_str(), Some("html.duckduckgo.com"));
        assert!(s.as_str().contains("q=rust+borrow+checker"));
        assert!(address("   ").is_err());
        assert_eq!(address("e.g. this").unwrap().host_str(), Some("html.duckduckgo.com"), "spaces mean a search");
    }

    #[test]
    fn local_files_load_as_pages_or_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<title>Local</title><p>Hello <a href='b.html'>b</a></p>").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "line 1\nline 2").unwrap();
        let b = Blocker::new();
        let page = load(&Url::from_directory_path(dir.path()).unwrap(), &b).unwrap();
        assert_eq!(page.title, "Local");
        assert!(page.links[0].ends_with("/b.html"));
        let text = load(&Url::from_file_path(dir.path().join("notes.txt")).unwrap(), &b).unwrap();
        assert!(matches!(&text.blocks[0], Block::Code { text, .. } if text.contains("line 2")));
        assert!(load(&Url::from_file_path(dir.path().join("missing.html")).unwrap(), &b).is_err());
        assert!(load(&Url::parse("ftp://x.org/").unwrap(), &b).is_err());
        assert!(load(&Url::parse("https://doubleclick.net/").unwrap(), &b).is_err(), "blocked hosts are not fetched");
    }

    #[test]
    fn a_local_server_page_is_fetched_and_read() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let Ok(mut s) = stream else { continue };
                let mut buf = [0u8; 2048];
                let n = std::io::Read::read(&mut s, &mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (kind, body) = if req.starts_with("GET /img") {
                    ("image/png", "PNG")
                } else {
                    ("text/html; charset=utf-8", "<title>Served</title><main><p>From the server, with <a href='/next'>a link</a>.</p></main>")
                };
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        let b = Blocker::new();
        let page = load(&Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap(), &b).unwrap();
        assert_eq!(page.title, "Served");
        assert_eq!(page.links, [format!("http://127.0.0.1:{port}/next")]);
        let err = load(&Url::parse(&format!("http://127.0.0.1:{port}/img")).unwrap(), &b).unwrap_err();
        assert!(matches!(err, Error::NotAPage { .. }), "{err}");
    }
}
