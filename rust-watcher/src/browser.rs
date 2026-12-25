//! Browser data merging for aw-watcher-enhanced.
//!
//! Queries aw-watcher-web buckets to merge URL/domain data into events
//! when the active app is a browser.

use std::sync::LazyLock;
use std::time::Instant;

use chrono::Utc;
use log::debug;
use regex::Regex;
use url::Url;

use crate::aw_client::AwClient;

/// Max age (seconds) before a web bucket event is considered stale.
/// The web extension stops heartbeating when the tab hasn't changed,
/// so we use a generous window. The caller only queries when the active
/// app is a browser, so the event is likely still the current tab.
const MAX_WEB_EVENT_AGE: f64 = 120.0;

/// Known browser app names (lowercase).
const BROWSER_APPS: &[&str] = &[
    "google chrome",
    "chrome",
    "firefox",
    "mozilla firefox",
    "safari",
    "microsoft edge",
    "edge",
    "msedge",
    "brave browser",
    "brave",
    "arc",
    "opera",
    "opera gx",
    "vivaldi",
    "chromium",
    "orion",
    "zen browser",
    "zen",
];

/// Check if the given app name is a known browser. Windows reports the
/// program file ("chrome.exe"), so the extension is ignored.
pub fn is_browser_app(app: &str) -> bool {
    let lower = app.to_lowercase();
    BROWSER_APPS.contains(&lower.strip_suffix(".exe").unwrap_or(&lower))
}

/// What a browser adds after the tab title: state labels, then its name, then
/// a private-mode mark and profile. In Edge on Windows the page count comes
/// first and the profile before the name.
static TITLE_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?: and \d+ more pages?(?: - .*)?",
        r"|(?: [-\x{2013}\x{2014}] (?:Audio playing|Audio muted|High memory usage",
        r"|[\d.,]+ [KMG]B|Network error|Crashed|Sleeping|Desktop content shared",
        r"|Camera recording|Microphone recording|Camera and microphone recording",
        r"|Part of (?:tab |unnamed )?.*?group.*?))*",
        r" [-\x{2013}\x{2014}] (?:Google Chrome|Microsoft Edge|Mozilla Firefox|Firefox",
        r"|Brave|Opera|Vivaldi|Chromium|Zen Browser)",
        r"(?: [(\[][A-Za-z ]+[)\]])?(?: [-\x{2013}\x{2014}] .*)?)$",
    ))
    .unwrap()
});

/// Whether `tab` is the tab shown by a window titled `window`. Exact, apart
/// from what the browser itself adds after it. A looser
/// match would accept the previous tab "Home" for "Home - My Bank" and record
/// the wrong URL as verified.
fn is_tab_of_window(window: &str, tab: &str) -> bool {
    if tab.is_empty() {
        return false;
    }
    if window == tab {
        return true;
    }
    // Edge puts a zero-width space in its own name.
    let window = window.replace('\u{200b}', "");
    let tab = tab.replace('\u{200b}', "");
    window
        .strip_prefix(tab.as_str())
        .is_some_and(|rest| rest.is_empty() || TITLE_TAIL.is_match(rest))
}

/// Whether to use a reported tab for this window. A tab on an excluded page
/// needs only its title in the window title, as whole words: if the exact match
/// fails on an unknown browser label or a new unread count in front, the
/// window is still redacted. This can hide another window with those words.
fn accept_tab(window: &str, tab: &str, excluded: bool) -> bool {
    if is_tab_of_window(window, tab) {
        return true;
    }
    let window = window.replace('\u{200b}', "");
    let tab = tab.replace('\u{200b}', "");
    excluded
        && !tab.is_empty()
        && window.match_indices(tab.as_str()).any(|(at, _)| {
            !window[..at].ends_with(char::is_alphanumeric)
                && !window[at + tab.len()..].starts_with(char::is_alphanumeric)
        })
}

/// The tab to use for a window, out of each browser's latest one. When tabs
/// of two browsers have the same title, an excluded one wins: the window may
/// be either, so it is redacted.
fn pick_tab(
    window: &str,
    tabs: impl IntoIterator<Item = BrowserData>,
    is_excluded_url: impl Fn(&str) -> bool,
) -> Option<BrowserData> {
    let mut found = None;
    for tab in tabs {
        let excluded = is_excluded_url(&tab.url);
        if accept_tab(window, &tab.tab_title, excluded) {
            if excluded {
                return Some(tab);
            }
            found.get_or_insert(tab);
        }
    }
    found
}

/// Browser data from aw-watcher-web.
#[derive(Debug, Clone)]
pub struct BrowserData {
    pub url: String,
    pub domain: String,
    pub tab_title: String,
}

/// Merges browser URL data from aw-watcher-web into enhanced events.
pub struct BrowserDataMerger {
    web_buckets: Vec<String>,
    buckets_last_refresh: Instant,
    bucket_refresh_interval: f64,
}

impl BrowserDataMerger {
    pub fn new(bucket_refresh_interval: f64) -> Self {
        Self {
            web_buckets: Vec::new(),
            buckets_last_refresh: Instant::now() - std::time::Duration::from_secs(999),
            bucket_refresh_interval,
        }
    }

    fn discover_web_buckets(&mut self, client: &AwClient) -> &[String] {
        let now = Instant::now();
        if now.duration_since(self.buckets_last_refresh).as_secs_f64()
            < self.bucket_refresh_interval
        {
            return &self.web_buckets;
        }

        match client.get_buckets() {
            Ok(buckets) => {
                self.web_buckets = buckets
                    .keys()
                    .filter(|id| id.starts_with("aw-watcher-web"))
                    .cloned()
                    .collect();
                self.buckets_last_refresh = now;
                if !self.web_buckets.is_empty() {
                    debug!("Found web buckets: {:?}", self.web_buckets);
                }
            }
            Err(e) => {
                debug!("Error discovering web buckets: {e}");
            }
        }

        &self.web_buckets
    }

    /// URL data for the tab shown by the window titled `window_title`, or
    /// `None` when no extension has reported that tab yet. With several
    /// browsers, only a bucket whose latest tab matches is used.
    pub fn get_browser_data(
        &mut self,
        client: &AwClient,
        window_title: &str,
        is_excluded_url: impl Fn(&str) -> bool,
    ) -> Option<BrowserData> {
        let mut tabs = Vec::new();
        for bucket_id in self.discover_web_buckets(client) {
            match client.get_events(bucket_id, 1) {
                Ok(events) => {
                    if events.is_empty() {
                        continue;
                    }
                    let event = &events[0];

                    // Check freshness — stale web events shouldn't be merged.
                    // Use timestamp + duration as the effective end time, since
                    // the web extension uses pulse merging (duration gets extended).
                    let effective_end = event.timestamp
                        + chrono::Duration::milliseconds((event.duration * 1000.0) as i64);
                    let age = (Utc::now() - effective_end).num_seconds() as f64;
                    if age > MAX_WEB_EVENT_AGE {
                        continue;
                    }

                    let url = event
                        .data
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if url.is_empty() {
                        continue;
                    }

                    let domain = Url::parse(url)
                        .ok()
                        .and_then(|u| u.host_str().map(|h| h.to_string()))
                        .unwrap_or_default();

                    let tab_title = event
                        .data
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    tabs.push(BrowserData {
                        url: url.to_string(),
                        domain,
                        tab_title,
                    });
                }
                Err(e) => {
                    debug!("Error querying bucket {bucket_id}: {e}");
                }
            }
        }

        pick_tab(window_title, tabs, is_excluded_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_tab_wins_over_another_browsers_same_title() {
        let tab = |url: &str| BrowserData {
            url: url.into(),
            domain: String::new(),
            tab_title: "Sign in".into(),
        };
        let excluded = |u: &str| u.contains("bank");
        for tabs in [
            [tab("https://shop.test"), tab("https://bank.test")],
            [tab("https://bank.test"), tab("https://shop.test")],
        ] {
            let got = pick_tab("Sign in - Google Chrome", tabs, excluded).unwrap();
            assert_eq!(got.url, "https://bank.test");
        }
        assert!(pick_tab("Other - Google Chrome", [tab("https://bank.test")], excluded).is_none());
    }

    #[test]
    fn test_is_browser_app() {
        assert!(is_browser_app("Google Chrome"));
        assert!(is_browser_app("Firefox"));
        assert!(is_browser_app("Safari"));
        assert!(is_browser_app("Arc"));
        assert!(is_browser_app("Zen Browser"));
        assert!(!is_browser_app("Code"));
        assert!(!is_browser_app("Slack"));
        // Windows program names.
        for app in ["chrome.exe", "msedge.exe", "Firefox.exe", "brave.exe"] {
            assert!(is_browser_app(app), "{app}");
        }
        assert!(!is_browser_app("Code.exe"));
    }

    #[test]
    fn tab_matches_only_its_own_window() {
        for window in [
            "Home",
            "Home - Google Chrome",
            "Home - Microsoft Edge - Work",
            "Home and 3 more pages - Work - Microsoft\u{200b} Edge",
            "Home \u{2014} Mozilla Firefox",
            "Home - Audio playing - Google Chrome - Work",
            "Home - High memory usage - 1.2 GB - Google Chrome - Work",
            "Home - Part of tab group \u{2705}Claude (MCP) - Sleeping - Microsoft Edge - Work",
            "Home - Part of unnamed Blue tab group - Google Chrome",
            "Home - Google Chrome (Incognito)",
            "Home - Microsoft Edge (InPrivate) - Work",
        ] {
            assert!(is_tab_of_window(window, "Home"), "{window}");
        }
        // The previous tab must not vouch for a different page.
        for window in [
            "Home - My Bank",
            "Home - My Bank - Google Chrome",
            "Home - My Bank - Audio playing - Google Chrome",
            "Home and Garden Bank - Google Chrome",
            "My Bank Home",
            "Homes",
        ] {
            assert!(!is_tab_of_window(window, "Home"), "{window}");
        }
        assert!(!is_tab_of_window("Home", ""));
        // An excluded page counts even with a label we don't know.
        let window = "My Bank - Some new label - Google Chrome";
        assert!(accept_tab(window, "My Bank", true));
        assert!(!accept_tab(window, "My Bank", false));
        assert!(!accept_tab(window, "", true));
        // Or when the page has since added something in front.
        assert!(accept_tab("(3) My Bank - Google Chrome", "My Bank", true));
        assert!(!accept_tab("(3) My Bank - Google Chrome", "My Bank", false));
        // Part of a word is another title.
        assert!(!accept_tab("Mailing lists - Google Chrome", "Mail", true));
        assert!(!accept_tab("Hotmail - Google Chrome", "mail", true));
    }
}
