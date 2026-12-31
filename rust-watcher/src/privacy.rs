//! Privacy filtering for aw-watcher-enhanced.
//!
//! The filter is evaluated once per capture on the RAW inputs (app, window
//! title, browser tab title, URL) before anything is derived from them. Every
//! derived field (document context, category, IT client, remote host, AI
//! assistant, meeting detection, OCR) must be computed only from the values in
//! the returned [`Decision`], never from the raw inputs.
//!
//! Rules:
//! - Sensitive apps (password managers) and `exclude_apps` drop the event.
//! - A title matching `exclude_titles` (window title or tab title) redacts the
//!   title and suppresses everything derived from it, including OCR.
//! - A URL matching `exclude_urls` redacts URL, domain and tab title and
//!   suppresses OCR.
//! - OCR text is scrubbed with `redact_patterns`; SSNs and card numbers are
//!   always scrubbed, emails and phone numbers when their flags are set.

use log::{debug, warn};
use regex::Regex;
use std::sync::LazyLock;

use crate::config::PrivacyConfig;

pub const REDACTED: &str = "[REDACTED]";

/// Sensitive app patterns that should always be excluded.
static SENSITIVE_APPS: &[&str] = &[
    "1password",
    "keepass",
    "lastpass",
    "bitwarden",
    "dashlane",
    "enpass",
    "roboform",
];

// Pre-compiled PII regexes
static EMAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b").unwrap()
});
static PHONE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:\+?1[-.\s]?)?\(?\d{3}\)?[-.\s]?\d{3}[-.\s]?\d{4}\b").unwrap()
});
static SSN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{3}[-.\s]?\d{2}[-.\s]?\d{4}\b").unwrap());
static CREDIT_CARD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d{4}[-.\s]?){3}\d{4}\b").unwrap());

/// Check if an app should always be treated as sensitive.
pub fn is_sensitive_app(app: &str) -> bool {
    let app_lower = app.to_lowercase();
    SENSITIVE_APPS.iter().any(|p| app_lower.contains(p))
}

/// Outcome of evaluating the privacy policy on one capture.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Drop the event entirely.
    Exclude,
    Allow(Allowed),
}

/// Values that are safe to record and to derive other fields from.
#[derive(Debug, Clone, PartialEq)]
pub struct Allowed {
    /// Title to record: the tab title for browsers when present, else the
    /// window title; `[REDACTED]` when a title rule matched.
    pub title: String,
    /// Empty when no URL or when it was redacted.
    pub url: String,
    pub domain: String,
    pub title_redacted: bool,
    pub url_redacted: bool,
}

impl Allowed {
    /// True when anything was redacted: OCR, document parsing and other
    /// content-derived enrichment must not run.
    pub fn is_redacted(&self) -> bool {
        self.title_redacted || self.url_redacted
    }

    /// Hide the title (and so everything derived from it).
    pub fn redact_title(&mut self) {
        self.title = REDACTED.to_string();
        self.title_redacted = true;
    }

    /// Title usable for derivation (categorization etc.); empty when redacted.
    pub fn derivable_title(&self) -> &str {
        if self.title_redacted {
            ""
        } else {
            &self.title
        }
    }
}

/// Privacy policy with all regexes compiled once.
pub struct PrivacyFilter {
    exclude_apps: Vec<String>,
    exclude_titles: Vec<Regex>,
    exclude_urls: Vec<Regex>,
    redact_patterns: Vec<Regex>,
    redact_emails: bool,
    redact_phones: bool,
}

fn compile_all(patterns: &[String], what: &str) -> Vec<Regex> {
    patterns
        .iter()
        .filter_map(|p| match Regex::new(p) {
            Ok(re) => Some(re),
            Err(e) => {
                warn!("Invalid {what} pattern '{p}': {e}");
                None
            }
        })
        .collect()
}

impl PrivacyFilter {
    pub fn new(config: &PrivacyConfig) -> Self {
        Self {
            exclude_apps: config
                .exclude_apps
                .iter()
                .map(|a| a.trim().to_lowercase())
                .filter(|a| !a.is_empty())
                .collect(),
            exclude_titles: compile_all(&config.exclude_titles, "exclude title"),
            exclude_urls: compile_all(&config.exclude_urls, "exclude URL"),
            redact_patterns: compile_all(&config.redact_patterns, "redact"),
            redact_emails: config.redact_emails,
            redact_phones: config.redact_phones,
        }
    }

    /// True when any `exclude_urls` rule is configured.
    pub fn has_url_rules(&self) -> bool {
        !self.exclude_urls.is_empty()
    }

    /// True when `url` matches an `exclude_urls` rule.
    pub fn is_excluded_url(&self, url: &str) -> bool {
        !url.is_empty() && self.exclude_urls.iter().any(|re| re.is_match(url))
    }

    /// True when free text (a file path, an IDE field) matches a title rule.
    pub fn is_sensitive_text(&self, text: &str) -> bool {
        self.title_matches(text)
    }

    pub fn is_excluded_app(&self, app: &str) -> bool {
        if is_sensitive_app(app) {
            return true;
        }
        let app = app.trim().to_lowercase();
        if app.is_empty() {
            return false;
        }
        // "1Password.exe" in the config also matches the macOS name "1Password".
        let app_stem = app.strip_suffix(".exe").unwrap_or(&app);
        self.exclude_apps.iter().any(|ex| {
            let ex_stem = ex.strip_suffix(".exe").unwrap_or(ex);
            app_stem == ex_stem || app_stem.contains(ex_stem) || ex_stem.contains(app_stem)
        })
    }

    fn title_matches(&self, title: &str) -> bool {
        !title.is_empty() && self.exclude_titles.iter().any(|re| re.is_match(title))
    }

    /// Evaluate the policy on raw inputs. `tab_title` and `url`/`domain` are
    /// empty for non-browser apps.
    pub fn evaluate(
        &self,
        app: &str,
        window_title: &str,
        tab_title: &str,
        url: &str,
        domain: &str,
    ) -> Decision {
        if self.is_excluded_app(app) {
            debug!("Excluding app: {app}");
            return Decision::Exclude;
        }

        let url_redacted = self.is_excluded_url(url);
        let title_redacted = self.title_matches(window_title) || self.title_matches(tab_title);

        let shown = if !tab_title.is_empty() {
            tab_title
        } else {
            window_title
        };
        let (url, domain) = if url_redacted {
            (String::new(), String::new())
        } else {
            (url.to_string(), domain.to_string())
        };
        Decision::Allow(Allowed {
            title: if title_redacted || url_redacted {
                REDACTED.to_string()
            } else {
                shown.to_string()
            },
            url,
            domain,
            // A redacted URL also hides the page title.
            title_redacted: title_redacted || url_redacted,
            url_redacted,
        })
    }

    /// Scrub free text (OCR output, LLM output): drop lines matching
    /// `redact_patterns`, then replace PII.
    pub fn scrub_text(&self, text: &str) -> String {
        let kept: Vec<&str> = text
            .lines()
            .filter(|l| !self.redact_patterns.iter().any(|re| re.is_match(l)))
            .collect();
        redact_pii(&kept.join("\n"), self.redact_emails, self.redact_phones)
    }

    /// Scrub a list of keywords: drop any matching `redact_patterns` or that
    /// become empty, replace PII in the rest.
    pub fn scrub_keywords(&self, keywords: &[String]) -> Vec<String> {
        keywords
            .iter()
            .filter(|k| !self.redact_patterns.iter().any(|re| re.is_match(k)))
            .map(|k| redact_pii(k, self.redact_emails, self.redact_phones))
            .filter(|k| !k.trim().is_empty())
            .collect()
    }

    /// Backstop for events built outside the enrichment path: drops the event
    /// on an excluded app and redacts title/URL fields in place.
    pub fn apply_to_event(&self, data: &mut serde_json::Map<String, serde_json::Value>) -> bool {
        let get = |k: &str| {
            data.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let (app, title, url, domain) = (get("app"), get("title"), get("url"), get("domain"));
        if title == REDACTED {
            // Already filtered by the enrichment path; only the app check applies.
            return !self.is_excluded_app(&app);
        }
        match self.evaluate(&app, &title, "", &url, &domain) {
            Decision::Exclude => false,
            Decision::Allow(a) => {
                if a.is_redacted() {
                    data.insert("title".into(), a.title.into());
                    for key in DERIVED_KEYS {
                        data.remove(*key);
                    }
                    if a.url_redacted {
                        data.insert("url".into(), REDACTED.into());
                        data.insert("domain".into(), REDACTED.into());
                    }
                }
                true
            }
        }
    }
}

/// Fields derived from title/URL/content; removed when a redaction applies.
pub const DERIVED_KEYS: &[&str] = &[
    "doc_file",
    "doc_project",
    "doc_type",
    "doc_ext",
    "category",
    "it_client",
    "it_tool",
    "remote_host",
    "ai_assistant",
    "ocr_keywords",
    "ocr_summary",
    "ocr_client",
    "ocr_project",
    "ai_suggested",
];

/// Redact PII. SSNs and card numbers are always replaced; emails and phone
/// numbers only when their flag is set.
pub fn redact_pii(text: &str, emails: bool, phones: bool) -> String {
    // Card numbers before SSN/phone: their digit groups would otherwise be
    // partially consumed by the shorter patterns.
    let mut result = CREDIT_CARD_RE.replace_all(text, "[CREDIT_CARD]").to_string();
    result = SSN_RE.replace_all(&result, "[SSN]").to_string();
    if emails {
        result = EMAIL_RE.replace_all(&result, "[EMAIL]").to_string();
    }
    if phones {
        result = PHONE_RE.replace_all(&result, "[PHONE]").to_string();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter() -> PrivacyFilter {
        PrivacyFilter::new(&PrivacyConfig::default())
    }

    fn allowed(d: Decision) -> Allowed {
        match d {
            Decision::Allow(a) => a,
            Decision::Exclude => panic!("expected Allow"),
        }
    }

    #[test]
    fn test_sensitive_apps() {
        assert!(is_sensitive_app("1Password"));
        assert!(is_sensitive_app("KeePass"));
        assert!(is_sensitive_app("bitwarden"));
        assert!(!is_sensitive_app("Code"));
        assert!(!is_sensitive_app("Chrome"));
    }

    #[test]
    fn test_redact_pii_flags() {
        let text = "Contact john@example.com or call 555-123-4567. SSN: 123-45-6789";
        let all = redact_pii(text, true, true);
        assert!(all.contains("[EMAIL]") && all.contains("[PHONE]") && all.contains("[SSN]"));
        assert!(!all.contains("john@example.com") && !all.contains("555-123-4567"));

        let none = redact_pii(text, false, false);
        assert!(none.contains("john@example.com"));
        assert!(none.contains("555-123-4567"));
        assert!(none.contains("[SSN]"), "SSN is always redacted");

        let emails_only = redact_pii(text, true, false);
        assert!(emails_only.contains("[EMAIL]") && emails_only.contains("555-123-4567"));
    }

    #[test]
    fn test_redact_credit_card() {
        let redacted = redact_pii("Card: 4111-1111-1111-1111", false, false);
        assert!(redacted.contains("[CREDIT_CARD]"));
        assert!(!redacted.contains("4111"));
    }

    #[test]
    fn test_exclude_sensitive_and_configured_apps() {
        let f = filter();
        assert_eq!(f.evaluate("1Password", "vault", "", "", ""), Decision::Exclude);
        // Config lists "Bitwarden.exe"; macOS reports "Bitwarden".
        let cfg = PrivacyConfig {
            exclude_apps: vec!["Signal.exe".into()],
            ..PrivacyConfig::default()
        };
        let f = PrivacyFilter::new(&cfg);
        assert_eq!(f.evaluate("Signal", "chat", "", "", ""), Decision::Exclude);
        assert_eq!(f.evaluate("signal.exe", "chat", "", "", ""), Decision::Exclude);
    }

    #[test]
    fn test_empty_app_is_not_excluded() {
        let f = filter();
        assert!(matches!(f.evaluate("", "main.rs", "", "", ""), Decision::Allow(_)));
    }

    #[test]
    fn test_window_title_redaction() {
        let a = allowed(filter().evaluate("Code", "My Password notes", "", "", ""));
        assert_eq!(a.title, REDACTED);
        assert!(a.title_redacted && a.is_redacted());
        assert_eq!(a.derivable_title(), "");
    }

    #[test]
    fn test_tab_title_cannot_unredact_window_title() {
        // Window title matches, clean tab title does not: still redacted.
        let a = allowed(filter().evaluate(
            "Google Chrome",
            "Secret plans - Google Chrome",
            "Plans",
            "https://docs.example/x",
            "docs.example",
        ));
        assert_eq!(a.title, REDACTED);
        assert!(a.is_redacted());
    }

    #[test]
    fn test_tab_title_redaction() {
        let a = allowed(filter().evaluate(
            "Google Chrome",
            "Docs - Google Chrome",
            "Private notes",
            "https://docs.example/x",
            "docs.example",
        ));
        assert_eq!(a.title, REDACTED);
        assert_eq!(a.url, "https://docs.example/x");
    }

    #[test]
    fn test_url_redaction_hides_url_domain_and_title() {
        let a = allowed(filter().evaluate(
            "Google Chrome",
            "Account - Google Chrome",
            "Account overview",
            "https://mybank.example/account",
            "mybank.example",
        ));
        assert!(a.url_redacted && a.title_redacted);
        assert_eq!(a.url, "");
        assert_eq!(a.domain, "");
        assert_eq!(a.title, REDACTED);
    }

    #[test]
    fn test_normal_event_uses_tab_title() {
        let a = allowed(filter().evaluate(
            "Google Chrome",
            "Rust docs - Google Chrome",
            "Rust docs",
            "https://doc.rust-lang.org",
            "doc.rust-lang.org",
        ));
        assert!(!a.is_redacted());
        assert_eq!(a.title, "Rust docs");
        assert_eq!(a.domain, "doc.rust-lang.org");
    }

    #[test]
    fn test_scrub_keywords_and_text() {
        let cfg = PrivacyConfig {
            redact_patterns: vec![r"(?i)token".into()],
            redact_emails: true,
            ..PrivacyConfig::default()
        };
        let f = PrivacyFilter::new(&cfg);
        assert_eq!(
            f.scrub_keywords(&["api_token".into(), "dev@example.com".into(), "project".into()]),
            vec!["[EMAIL]".to_string(), "project".to_string()]
        );
        let text = f.scrub_text("hello\nmy token is abc\nmail dev@example.com");
        assert!(!text.contains("abc"));
        assert!(text.contains("[EMAIL]"));
        assert!(text.contains("hello"));
    }

    #[test]
    fn test_apply_to_event_backstop() {
        let f = filter();
        let mut data = serde_json::Map::new();
        data.insert("app".into(), "Code".into());
        data.insert("title".into(), "secret.txt - Code".into());
        data.insert("doc_file".into(), "secret.txt".into());
        data.insert("category".into(), "Development".into());
        assert!(f.apply_to_event(&mut data));
        assert_eq!(data["title"], REDACTED);
        assert!(!data.contains_key("doc_file"));
        assert!(!data.contains_key("category"));

        let mut data = serde_json::Map::new();
        data.insert("app".into(), "1Password".into());
        data.insert("title".into(), REDACTED.into());
        assert!(!f.apply_to_event(&mut data));
    }
}
