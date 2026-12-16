//! Meeting detection for aw-watcher-enhanced.
//!
//! Primary signal (macOS 14.2+): which process holds the microphone, from
//! Core Audio (see [`crate::av_devices`]). A call is on when a known call app
//! or a browser has an active input stream, whatever window is focused.
//! Dictation and assistant apps are never calls. A call must hold the mic
//! for [`START_DELAY`] before it starts and be gone for [`END_DELAY`] before
//! it ends, so short voice notes and brief mutes don't split events.
//!
//! Fallback (older macOS, Windows, Linux): focused app name, window title
//! and URL heuristics, plus known meeting helper processes.

use std::collections::HashMap;
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;

use crate::av_devices;

/// A call must hold the mic this long before it counts.
pub const START_DELAY: Duration = Duration::from_secs(15);
/// A call ends only after the mic has been released this long.
pub const END_DELAY: Duration = Duration::from_secs(30);

const BROWSER: &str = "Browser";

/// Bundle-id prefixes whose mic use means a call. Longest prefix wins; apps
/// hold the mic from helper processes (`com.microsoft.teams2.modulehost`,
/// `com.google.Chrome.helper`), hence prefixes.
const BUNDLE_MARKERS: &[(&str, &str)] = &[
    ("com.microsoft.teams", "Microsoft Teams"),
    ("us.zoom", "Zoom"),
    ("com.electron.8x8", "8x8"),
    ("com.8x8", "8x8"),
    ("Cisco-Systems.Spark", "WebEx"),
    ("Cisco-Systems.CiscoSpark", "WebEx"),
    ("com.cisco.webex", "WebEx"),
    ("com.webex", "WebEx"),
    ("com.tinyspeck.slackmacgap", "Slack"),
    ("com.hnc.Discord", "Discord"),
    ("com.apple.FaceTime", "FaceTime"),
    ("com.ringcentral", "RingCentral"),
    ("com.skype", "Skype"),
    ("com.microsoft.edgemac", BROWSER),
    ("com.google.Chrome", BROWSER),
    ("com.brave.Browser", BROWSER),
    ("company.thebrowser.Browser", BROWSER),
    ("com.apple.Safari", BROWSER),
    ("org.mozilla.firefox", BROWSER),
    ("com.vivaldi.Vivaldi", BROWSER),
    ("com.operasoftware.Opera", BROWSER),
];

/// Dictation and assistant apps: talking to a computer, not a call. Wins
/// over [`BUNDLE_MARKERS`].
const ASSISTANT_BUNDLES: &[&str] = &[
    "com.anthropic.",
    "com.openai.",
    "com.spokenly",
    "com.superduper.superwhisper",
    "com.electron.wispr-flow",
    "com.wispr",
    "com.goodsnooze.MacWhisper",
    "com.apple.Siri",
    "com.apple.assistant",
    "com.apple.SpeechRecognitionCore",
    "com.apple.speech.",
];

/// Platform for a mic-holding bundle id, or `None` if it is not a call app.
pub fn platform_for_bundle(bundle_id: &str) -> Option<&'static str> {
    if ASSISTANT_BUNDLES.iter().any(|p| bundle_id.starts_with(p)) {
        return None;
    }
    BUNDLE_MARKERS
        .iter()
        .filter(|(prefix, _)| bundle_id.starts_with(prefix))
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, platform)| *platform)
}

/// Name a browser call from the focused tab's URL when it is a known
/// meeting page; otherwise keep the generic "Browser".
fn name_browser_call(url: &str) -> &'static str {
    let u = url.to_ascii_lowercase();
    if u.contains("meet.google.com/") {
        "Google Meet"
    } else if u.contains("teams.microsoft.com") || u.contains("teams.live.com") {
        "Microsoft Teams"
    } else if u.contains("zoom.us/wc") || u.contains("app.zoom.us") {
        "Zoom"
    } else if u.contains("webex.com") {
        "WebEx"
    } else if u.contains("whereby.com/") {
        "Whereby"
    } else {
        BROWSER
    }
}

/// The call platform from the current mic holders, ignoring our own pid.
/// A dedicated call app beats a browser.
fn platform_from_holders(holders: &[av_devices::MicHolder], own_pid: u32) -> Option<&'static str> {
    let platforms: Vec<&'static str> = holders
        .iter()
        .filter(|h| h.pid != own_pid)
        .filter_map(|h| h.bundle_id.as_deref().and_then(platform_for_bundle))
        .collect();
    platforms
        .iter()
        .copied()
        .find(|p| *p != BROWSER)
        .or_else(|| platforms.first().copied())
}

/// Current meeting state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeetingStatus {
    pub in_meeting: bool,
    pub platform: String,
    /// The call app holds the microphone (mic signal only).
    pub mic_active: bool,
    pub camera_active: bool,
}

/// Start/end smoothing over a raw "call app holds the mic" signal.
#[derive(Debug, Default)]
struct Hysteresis {
    candidate_since: Option<Instant>,
    active: Option<String>,
    last_seen: Option<Instant>,
}

impl Hysteresis {
    fn step(&mut self, raw: Option<&str>, now: Instant) -> Option<String> {
        match raw {
            Some(platform) => {
                self.last_seen = Some(now);
                match &mut self.active {
                    Some(active) => {
                        // Keep a specific name over the generic "Browser".
                        if platform != BROWSER || active == BROWSER {
                            *active = platform.to_string();
                        }
                    }
                    None => {
                        let since = *self.candidate_since.get_or_insert(now);
                        if now.duration_since(since) >= START_DELAY {
                            self.active = Some(platform.to_string());
                        }
                    }
                }
            }
            None => {
                self.candidate_since = None;
                let gone_long = self
                    .last_seen
                    .map_or(true, |t| now.duration_since(t) >= END_DELAY);
                if gone_long {
                    self.active = None;
                }
            }
        }
        self.active.clone()
    }
}

pub struct MeetingDetector {
    process_cache: ProcessCache,
    hysteresis: Hysteresis,
    own_pid: u32,
}

impl MeetingDetector {
    pub fn new() -> Self {
        Self {
            process_cache: ProcessCache::new(),
            hysteresis: Hysteresis::default(),
            own_pid: std::process::id(),
        }
    }

    /// Detect whether the user is in a meeting. `app`, `title` and `url` are
    /// the focused window's (already privacy-filtered) values; they only name
    /// the call or drive the fallback.
    pub fn detect(
        &mut self,
        app: &str,
        title: &str,
        url: &str,
        detect_subprocess: bool,
    ) -> MeetingStatus {
        match av_devices::mic_holders() {
            Some(holders) => {
                let raw = platform_from_holders(&holders, self.own_pid).map(|p| {
                    if p == BROWSER {
                        name_browser_call(url)
                    } else {
                        p
                    }
                });
                match self.hysteresis.step(raw, Instant::now()) {
                    Some(platform) => MeetingStatus {
                        in_meeting: true,
                        platform,
                        // Smoothed like in_meeting, so a brief mute or
                        // mic release doesn't change the event and split
                        // merged heartbeats.
                        mic_active: true,
                        camera_active: av_devices::camera_in_use().unwrap_or(false),
                    },
                    None => MeetingStatus::default(),
                }
            }
            None => {
                let (in_meeting, platform) =
                    self.detect_fallback(app, title, url, detect_subprocess);
                MeetingStatus {
                    in_meeting,
                    platform: platform.to_string(),
                    mic_active: false,
                    camera_active: in_meeting && av_devices::camera_in_use().unwrap_or(false),
                }
            }
        }
    }

    /// Heuristics for systems without the Core Audio process list.
    fn detect_fallback(
        &mut self,
        app_name: &str,
        title: &str,
        url: &str,
        detect_subprocess: bool,
    ) -> (bool, &'static str) {
        if app_name.is_empty() {
            return (false, "");
        }
        let app_lower = app_name.to_lowercase();

        for (re, platform) in MEETING_APP_PATTERNS.iter() {
            if re.is_match(&app_lower) {
                // Chat apps need title confirmation
                if matches!(*platform, "Slack" | "Discord" | "Microsoft Teams") {
                    if MEETING_TITLE_PATTERNS.iter().any(|p| p.is_match(title))
                        || title.to_lowercase().contains("huddle")
                    {
                        return (true, platform);
                    }
                    continue;
                }
                return (true, platform);
            }
        }

        if !url.is_empty() && MEET_URL_RE.is_match(url) {
            return (true, "Google Meet");
        }

        if detect_subprocess {
            for &(proc_name, platform) in MEETING_PROCESSES {
                if self.process_cache.check(proc_name) {
                    return (true, platform);
                }
            }
        }

        (false, "")
    }
}

// ── Fallback heuristics ──────────────────────────────────────────────────

/// Meeting app patterns: (regex, platform name).
static MEETING_APP_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (Regex::new(r"(?i)zoom\.us|zoom").unwrap(), "Zoom"),
        (Regex::new(r"(?i)microsoft teams|teams").unwrap(), "Microsoft Teams"),
        (Regex::new(r"(?i)facetime").unwrap(), "FaceTime"),
        (Regex::new(r"(?i)cisco webex|webex").unwrap(), "WebEx"),
        (Regex::new(r"(?i)slack").unwrap(), "Slack"),
        (Regex::new(r"(?i)discord").unwrap(), "Discord"),
        (Regex::new(r"(?i)skype").unwrap(), "Skype"),
        (Regex::new(r"(?i)google meet").unwrap(), "Google Meet"),
        (Regex::new(r"(?i)bluejeans").unwrap(), "BlueJeans"),
        (Regex::new(r"(?i)goto\s?meeting|gotomeeting").unwrap(), "GoToMeeting"),
        (Regex::new(r"(?i)ringcentral").unwrap(), "RingCentral"),
        (Regex::new(r"(?i)whereby").unwrap(), "Whereby"),
    ]
});

/// Title patterns indicating an active meeting/call.
static MEETING_TITLE_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?i)meeting|call|conference").unwrap(),
        Regex::new(r"(?i)screen\s*shar").unwrap(),
    ]
});

static MEET_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)meet\.google\.com/[a-z]{3}-[a-z]{4}-[a-z]{3}").unwrap()
});

#[cfg(target_os = "macos")]
const MEETING_PROCESSES: &[(&str, &str)] = &[("CptHost", "Zoom"), ("WebexMTA", "WebEx")];

#[cfg(target_os = "windows")]
const MEETING_PROCESSES: &[(&str, &str)] = &[("CptHost.exe", "Zoom")];

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const MEETING_PROCESSES: &[(&str, &str)] = &[];

/// Process check cache with a TTL (one entry per known process name).
struct ProcessCache {
    entries: HashMap<&'static str, (bool, Instant)>,
}

impl ProcessCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn check(&mut self, process_name: &'static str) -> bool {
        let now = Instant::now();
        if let Some((running, ts)) = self.entries.get(process_name) {
            if now.duration_since(*ts) < Duration::from_secs(10) {
                return *running;
            }
        }
        let running = check_process_running(process_name);
        self.entries.insert(process_name, (running, now));
        running
    }
}

fn check_process_running(process_name: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        Command::new("pgrep")
            .args(["-x", process_name])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {process_name}")])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .to_lowercase()
                    .contains(&process_name.to_lowercase())
            })
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (process_name, Command::new("true"));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av_devices::MicHolder;

    fn holder(pid: u32, bundle: &str) -> MicHolder {
        MicHolder {
            pid,
            bundle_id: Some(bundle.into()),
        }
    }

    #[test]
    fn bundle_mapping_uses_prefix_and_denylist() {
        assert_eq!(
            platform_for_bundle("com.microsoft.teams2.modulehost"),
            Some("Microsoft Teams")
        );
        assert_eq!(platform_for_bundle("com.google.Chrome.helper"), Some(BROWSER));
        assert_eq!(platform_for_bundle("us.zoom.xos"), Some("Zoom"));
        assert_eq!(platform_for_bundle("com.tinyspeck.slackmacgap.helper"), Some("Slack"));
        assert_eq!(platform_for_bundle("com.anthropic.claudefordesktop"), None);
        assert_eq!(platform_for_bundle("com.openai.chat"), None);
        assert_eq!(platform_for_bundle("com.spotify.client"), None);
    }

    #[test]
    fn call_app_beats_browser_and_own_pid_is_ignored() {
        let hs = vec![holder(10, "com.google.Chrome.helper"), holder(11, "us.zoom.xos")];
        assert_eq!(platform_from_holders(&hs, 1), Some("Zoom"));
        assert_eq!(platform_from_holders(&[holder(1, "us.zoom.xos")], 1), None);
        assert_eq!(platform_from_holders(&[], 1), None);
    }

    #[test]
    fn browser_call_named_from_url() {
        assert_eq!(name_browser_call("https://meet.google.com/abc-defg-hij"), "Google Meet");
        assert_eq!(name_browser_call("https://teams.microsoft.com/v2/"), "Microsoft Teams");
        assert_eq!(name_browser_call("https://example.com"), BROWSER);
    }

    #[test]
    fn hysteresis_start_and_end_delays() {
        let t0 = Instant::now();
        let mut h = Hysteresis::default();
        assert_eq!(h.step(Some("Zoom"), t0), None);
        assert_eq!(h.step(Some("Zoom"), t0 + Duration::from_secs(10)), None);
        assert_eq!(h.step(Some("Zoom"), t0 + Duration::from_secs(16)), Some("Zoom".into()));
        // Brief mic release does not end the call.
        assert_eq!(h.step(None, t0 + Duration::from_secs(30)), Some("Zoom".into()));
        assert_eq!(h.step(None, t0 + Duration::from_secs(45)), Some("Zoom".into()));
        assert_eq!(h.step(None, t0 + Duration::from_secs(47)), None);
    }

    #[test]
    fn hysteresis_short_mic_use_never_starts() {
        let t0 = Instant::now();
        let mut h = Hysteresis::default();
        assert_eq!(h.step(Some("Slack"), t0), None);
        assert_eq!(h.step(None, t0 + Duration::from_secs(5)), None);
        // The candidate restarts after a gap.
        assert_eq!(h.step(Some("Slack"), t0 + Duration::from_secs(20)), None);
    }

    #[test]
    fn hysteresis_keeps_specific_name_over_browser() {
        let t0 = Instant::now();
        let mut h = Hysteresis::default();
        h.step(Some("Google Meet"), t0);
        h.step(Some("Google Meet"), t0 + Duration::from_secs(15));
        // Focus moved off the Meet tab: still the same browser call.
        assert_eq!(
            h.step(Some(BROWSER), t0 + Duration::from_secs(20)),
            Some("Google Meet".into())
        );
    }

    #[test]
    fn fallback_detects_zoom_and_meet_but_not_chat() {
        let mut d = MeetingDetector::new();
        assert_eq!(d.detect_fallback("zoom.us", "Zoom Meeting", "", false), (true, "Zoom"));
        assert!(!d.detect_fallback("Slack", "general - my-workspace", "", false).0);
        assert_eq!(d.detect_fallback("Slack", "Huddle with team", "", false), (true, "Slack"));
        assert!(!d.detect_fallback("Microsoft Teams", "Chat | Microsoft Teams", "", false).0);
        assert_eq!(
            d.detect_fallback("Chrome", "Meet", "https://meet.google.com/abc-defg-hij", false),
            (true, "Google Meet")
        );
        assert!(!d.detect_fallback("Code", "main.rs", "", false).0);
    }
}
