//! Ad and tracker blocking. Pages are read without scripts, iframes or styles, which removes
//! most ads already; this drops what is left: links and images to ad and tracking hosts, and
//! elements whose class or id names them as ads, cookie banners, newsletter boxes or social
//! widgets. Users can add rules in the familiar filter-list syntax (`||host^`, `##.class`,
//! `###id`, a bare host per line).

use std::collections::HashSet;

/// Hosts (and their subdomains) that serve ads or track.
const HOSTS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "google-analytics.com",
    "googletagmanager.com",
    "googletagservices.com",
    "adservice.google.com",
    "amazon-adsystem.com",
    "adnxs.com",
    "adsrvr.org",
    "advertising.com",
    "taboola.com",
    "outbrain.com",
    "criteo.com",
    "criteo.net",
    "scorecardresearch.com",
    "quantserve.com",
    "quantcount.com",
    "moatads.com",
    "pubmatic.com",
    "rubiconproject.com",
    "openx.net",
    "casalemedia.com",
    "smartadserver.com",
    "yieldmo.com",
    "media.net",
    "zedo.com",
    "adform.net",
    "bidswitch.net",
    "sharethrough.com",
    "teads.tv",
    "hotjar.com",
    "mixpanel.com",
    "segment.io",
    "segment.com",
    "fullstory.com",
    "newrelic.com",
    "nr-data.net",
    "chartbeat.com",
    "chartbeat.net",
    "branch.io",
    "adroll.com",
    "bat.bing.com",
    "ads.linkedin.com",
    "ads-twitter.com",
    "analytics.twitter.com",
    "connect.facebook.net",
    "pixel.facebook.com",
    "ads.yahoo.com",
    "carbonads.com",
    "carbonads.net",
    "buysellads.com",
    "ezoic.net",
    "mediavine.com",
    "propellerads.com",
    "popads.net",
];

/// Class or id words (split on `-`, `_` and spaces) that mark boilerplate to drop.
const WORDS: &[&str] = &[
    "ad",
    "ads",
    "adv",
    "advert",
    "adverts",
    "advertisement",
    "advertising",
    "adsbygoogle",
    "adslot",
    "adunit",
    "adbox",
    "sponsor",
    "sponsored",
    "promo",
    "promoted",
    "cookie",
    "cookies",
    "consent",
    "gdpr",
    "newsletter",
    "paywall",
    "popup",
    "taboola",
    "outbrain",
    "social",
    "share",
    "sharing",
    "sharebar",
];

#[derive(Clone, Debug, Default)]
pub struct Blocker {
    hosts: HashSet<String>,
    words: HashSet<String>,
    classes: HashSet<String>,
    ids: HashSet<String>,
    /// Blocking is on (a page can be read unfiltered).
    pub enabled: bool,
}

impl Blocker {
    /// The built-in rules.
    pub fn new() -> Self {
        Self {
            hosts: HOSTS.iter().map(|h| h.to_string()).collect(),
            words: WORDS.iter().map(|w| w.to_string()).collect(),
            classes: HashSet::new(),
            ids: HashSet::new(),
            enabled: true,
        }
    }

    /// Add rules from a filter list: `||host^`, `host`, `##.class`, `###id`; `!` comments and
    /// rules this blocker does not understand are skipped. Returns how many were added.
    pub fn add_list(&mut self, text: &str) -> usize {
        let mut added = 0;
        for line in text.lines().map(str::trim).take(200_000) {
            if line.is_empty() || line.starts_with('!') || line.starts_with('[') || line.starts_with("@@") {
                continue;
            }
            if let Some(id) = line.strip_prefix("###") {
                if is_name(id) {
                    added += usize::from(self.ids.insert(id.to_ascii_lowercase()));
                }
                continue;
            }
            if let Some(class) = line.strip_prefix("##.") {
                if is_name(class) {
                    added += usize::from(self.classes.insert(class.to_ascii_lowercase()));
                }
                continue;
            }
            let host = line.strip_prefix("||").map(|h| h.trim_end_matches('^')).unwrap_or(line);
            let host = host.strip_prefix("0.0.0.0 ").or_else(|| host.strip_prefix("127.0.0.1 ")).unwrap_or(host).trim();
            if is_host(host) {
                added += usize::from(self.hosts.insert(host.to_ascii_lowercase()));
            }
        }
        added
    }

    pub fn rules(&self) -> usize {
        self.hosts.len() + self.words.len() + self.classes.len() + self.ids.len()
    }

    /// The host or one of its parent domains is blocked.
    pub fn blocks_host(&self, host: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let mut rest = host.as_str();
        loop {
            if self.hosts.contains(rest) {
                return true;
            }
            match rest.split_once('.') {
                Some((_, parent)) if parent.contains('.') => rest = parent,
                _ => return false,
            }
        }
    }

    pub fn blocks_url(&self, url: &url::Url) -> bool {
        url.host_str().is_some_and(|h| self.blocks_host(h))
    }

    /// An element whose class or id names it as an ad or other boilerplate.
    pub fn blocks_element(&self, class: Option<&str>, id: Option<&str>) -> bool {
        if !self.enabled {
            return false;
        }
        let id = id.map(str::to_ascii_lowercase);
        if id.as_ref().is_some_and(|i| self.ids.contains(i) || self.matches_words(i)) {
            return true;
        }
        class.is_some_and(|c| {
            c.split_whitespace().map(str::to_ascii_lowercase).any(|c| self.classes.contains(&c) || self.matches_words(&c))
        })
    }

    fn matches_words(&self, name: &str) -> bool {
        name.split(['-', '_', ' ']).any(|w| self.words.contains(w))
    }
}

fn is_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_host(s: &str) -> bool {
    s.contains('.')
        && !s.starts_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_their_subdomains_are_blocked() {
        let b = Blocker::new();
        assert!(b.blocks_host("doubleclick.net"));
        assert!(b.blocks_host("stats.g.doubleclick.net"));
        assert!(b.blocks_host("WWW.GoogleTagManager.com."));
        assert!(!b.blocks_host("docs.rs"));
        assert!(!b.blocks_host("net"));
        assert!(b.blocks_url(&url::Url::parse("https://cdn.taboola.com/x.js").unwrap()));
    }

    #[test]
    fn class_and_id_words_mark_boilerplate() {
        let b = Blocker::new();
        assert!(b.blocks_element(Some("sidebar ad-slot"), None));
        assert!(b.blocks_element(None, Some("cookie_banner")));
        assert!(b.blocks_element(Some("Sponsored"), None));
        assert!(!b.blocks_element(Some("header thread download"), Some("main")), "words, not substrings");
        let mut off = Blocker::new();
        off.enabled = false;
        assert!(!off.blocks_element(Some("ad"), None));
        assert!(!off.blocks_host("doubleclick.net"));
    }

    #[test]
    fn filter_lists_add_hosts_classes_and_ids() {
        let mut b = Blocker::new();
        let n = b.add_list("! comment\n||ads.example.com^\ntracker.example.org\n0.0.0.0 pixel.example.net\n##.promo-box\n###sticky-footer\n##div[weird]\n/regex/\n");
        assert_eq!(n, 5);
        assert!(b.blocks_host("ads.example.com"));
        assert!(b.blocks_host("x.tracker.example.org"));
        assert!(b.blocks_host("pixel.example.net"));
        assert!(b.blocks_element(Some("promo-box"), None));
        assert!(b.blocks_element(None, Some("sticky-footer")));
        assert!(!b.blocks_host("example.com"));
    }
}
