mod av_devices;
mod aw_client;
mod browser;
mod categorizer;
mod config;
mod document;
mod file_tracker;
mod idle;
mod ide_merger;
mod llm;
mod llm_cache;
mod meeting;
mod ocr;
mod os_events;
mod privacy;
mod window;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use clap::Parser;
use log::{debug, error, info, warn};

use aw_client::{AwClient, Event};
use window::WindowInfo;

const WATCHER_NAME: &str = "aw-watcher-enhanced";

/// Enhanced ActivityWatch watcher with rich context capture.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Use testing server (port 5666)
    #[arg(long)]
    testing: bool,

    /// Enable verbose debug logging
    #[arg(short, long)]
    verbose: bool,

    /// Skip OCR/LLM features
    #[arg(long)]
    no_ocr: bool,

    /// Skip file watching
    #[arg(long)]
    no_file_watch: bool,
}

/// Shared state between heartbeat and enrichment threads.
struct SharedState {
    /// Stable enriched data for heartbeat merging (excludes volatile fields).
    enriched_data: Option<serde_json::Map<String, serde_json::Value>>,
    /// The (app, title) key the enriched data belongs to.
    enriched_window_key: Option<(String, String)>,
}

/// Fields that change every enrichment cycle (OCR, file activity, OS events).
/// These break pulse merging and are sent to a separate snapshot bucket.
const VOLATILE_KEYS: &[&str] = &[
    "ocr_keywords",
    "ocr_summary",
    "ocr_project",
    "ocr_client",
    "ai_suggested",
    "recent_files",
    "os_events",
];

/// Add the LLM's guesses to `data`, scrubbed, and name the ones added in
/// `ai_suggested`.
fn insert_llm_fields(
    data: &mut serde_json::Map<String, serde_json::Value>,
    summary: llm::LlmSummary,
    privacy_filter: &privacy::PrivacyFilter,
) {
    let mut suggested: Vec<serde_json::Value> = Vec::new();
    for (key, value) in [
        ("ocr_summary", summary.summary),
        ("ocr_client", summary.client),
        ("ocr_project", summary.project),
    ] {
        if let Some(v) = value {
            data.insert(key.into(), privacy_filter.scrub_text(&v).into());
            suggested.push(key.into());
        }
    }
    if !suggested.is_empty() {
        data.insert("ai_suggested".into(), suggested.into());
    }
}

/// Move the volatile fields out of `data`, flattened for the snapshot bucket.
fn split_volatile(
    data: &mut serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut volatile = serde_json::Map::new();
    for &key in VOLATILE_KEYS {
        if let Some(v) = data.remove(key) {
            // Flatten arrays/objects to strings for AW UI compatibility
            let flat = flatten_value(key, v);
            volatile.insert(key.into(), flat);
        }
    }
    volatile
}

fn main() {
    let args = Args::parse();

    // Initialize logging
    let log_level = if args.verbose { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(log_level))
        .format_timestamp_millis()
        .init();

    info!("Starting {WATCHER_NAME}");

    // Check Accessibility permission (macOS) — required for AX API window capture.
    // If not granted, opens System Settings prompt for the user to approve.
    #[cfg(target_os = "macos")]
    {
        if !check_accessibility_permission() {
            warn!("Accessibility permission not granted — window titles will be unavailable");
            warn!("Please grant access in System Settings → Privacy & Security → Accessibility");
        }
    }

    // Load configuration
    let config = config::load_config();
    info!(
        "Config: heartbeat={}s, enrichment={}s, idle_threshold={}s",
        config.watcher.heartbeat_interval,
        config.watcher.poll_time,
        config.smart_capture.idle_threshold
    );

    // Set up signal handling
    let running = Arc::new(AtomicBool::new(true));
    {
        let running = running.clone();
        ctrlc::set_handler(move || {
            info!("Received interrupt, shutting down...");
            running.store(false, Ordering::SeqCst);
        })
        .expect("Error setting Ctrl-C handler");
    }

    // Connect to ActivityWatch server
    let client = match AwClient::new(WATCHER_NAME, args.testing) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            error!("Failed to create AW client: {e}");
            std::process::exit(1);
        }
    };

    let bucket_id = format!("{}_{}", WATCHER_NAME, client.hostname);

    // Wait for server to be available
    info!("Waiting for aw-server...");
    for _ in 0..30 {
        if client.is_alive() {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }

    // Create buckets — main (stable, mergeable) + snapshot (volatile OCR/files)
    if let Err(e) = client.create_bucket(&bucket_id, "currentwindow") {
        error!("Failed to create bucket: {e}");
        std::process::exit(1);
    }
    let snapshot_bucket_id = format!("{}_snapshot_{}", WATCHER_NAME, client.hostname);
    if let Err(e) = client.create_bucket(&snapshot_bucket_id, "enrichment-snapshot") {
        warn!("Failed to create snapshot bucket: {e} — volatile data won't be stored");
    }
    info!("Bucket ready: {bucket_id}");

    // Shared state between threads
    let shared = Arc::new(Mutex::new(SharedState {
        enriched_data: None,
        enriched_window_key: None,
    }));

    // Track window changes for the enrichment thread
    let window_changed = Arc::new(AtomicBool::new(true));

    // Start file activity tracker
    let file_tracker = if !args.no_file_watch {
        let mut tracker = file_tracker::FileActivityTracker::new(50);
        tracker.start(None);
        Some(Arc::new(Mutex::new(tracker)))
    } else {
        None
    };

    // ── Enrichment thread ────────────────────────────────────────────────
    let enrichment_handle = {
        let running = running.clone();
        let shared = shared.clone();
        let window_changed = window_changed.clone();
        let client = client.clone();
        let config = config.clone();
        let file_tracker = file_tracker.clone();
        let no_ocr = args.no_ocr;
        let snapshot_bucket_id = snapshot_bucket_id.clone();

        thread::Builder::new()
            .name("enrichment".into())
            .spawn(move || {
                info!("Enrichment thread started");

                let mut browser_merger =
                    browser::BrowserDataMerger::new(config.browser.bucket_refresh_interval as f64);
                let mut ide_merger = ide_merger::IdeDataMerger::new();
                let privacy_filter = privacy::PrivacyFilter::new(&config.privacy);
                let mut idle_detector =
                    idle::IdleDetector::new(config.smart_capture.idle_threshold);
                let mut meeting_detector = meeting::MeetingDetector::new();
                let mut ocr_engine = if !no_ocr && config.ocr.enabled {
                    let engine = ocr::OcrEngine::new(
                        config.smart_capture.min_ocr_interval,
                        config.ocr.max_keywords,
                    );
                    if engine.is_available() {
                        info!("OCR engine available");
                        Some(engine)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut os_listener = os_events::OsEventListener::new(100);
                os_listener.start();

                let _llm_client = if !no_ocr && config.llm.enabled {
                    let c = llm::LlmClient::new(&config.llm);
                    if c.is_available() {
                        info!("LLM (Ollama) available: {}", config.llm.model);
                        Some(c)
                    } else {
                        info!("LLM (Ollama) not available, skipping OCR summarization");
                        None
                    }
                } else {
                    None
                };

                let poll_time_ms = (config.watcher.poll_time * 1000.0) as u64;

                // LLM cache: avoids re-calling Ollama when a focused window shows
                // unchanged content. Without this, sitting on one window burns ~4s
                // of LLM per 5s enrichment cycle indefinitely.
                let mut llm_cache = llm_cache::LlmCache::new(300, 64);
                let mut last_stats_log = Instant::now();
                // Browser app whose URL aw-watcher-web has not reported yet. Its
                // window is held back for URL_GRACE so an `exclude_urls` page
                // isn't recorded while the extension catches up.
                let mut url_wait: Option<UrlWait> = None;
                const URL_GRACE: Duration = Duration::from_secs(10);

                while running.load(Ordering::SeqCst) {
                    // Log cache stats every 5 minutes so 24/7 operators can see
                    // how much LLM work is being saved.
                    if last_stats_log.elapsed().as_secs() >= 300 {
                        if llm_cache.hits + llm_cache.misses > 0 {
                            info!(
                                "LLM cache: {} hits, {} misses, {}% hit rate, {} entries",
                                llm_cache.hits,
                                llm_cache.misses,
                                llm_cache.hit_rate_pct(),
                                llm_cache.len()
                            );
                        }
                        last_stats_log = Instant::now();
                    }
                    // Wait for window change or periodic timeout
                    let mut waited = 0u64;
                    // Re-check every second while a browser URL is pending.
                    let pending = url_wait
                        .as_ref()
                        .is_some_and(|w| w.title_since.elapsed() < URL_GRACE);
                    let wait_ms = if pending { poll_time_ms.min(1000) } else { poll_time_ms };
                    while waited < wait_ms && running.load(Ordering::SeqCst) {
                        if window_changed.swap(false, Ordering::SeqCst) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                        waited += 100;
                    }

                    if !running.load(Ordering::SeqCst) {
                        break;
                    }

                    // Capture full enriched state
                    if let Some(info) = window::get_current_window() {
                        // Gather raw browser data first so the privacy policy sees
                        // every input before anything is derived from it.
                        let mut raw_tab_title = String::new();
                        let mut raw_url = String::new();
                        let mut raw_domain = String::new();
                        if config.browser.enabled && browser::is_browser_app(&info.app) {
                            // Only data for the tab this window shows: the
                            // extension's latest event may be another tab's.
                            if let Some(bd) = browser_merger.get_browser_data(
                                &client,
                                &info.title,
                                |u| privacy_filter.is_excluded_url(u),
                            ) {
                                raw_tab_title = bd.tab_title;
                                raw_url = bd.url;
                                raw_domain = bd.domain;
                            }
                        }

                        // A browser page with no verified URL yet may be one that
                        // `exclude_urls` would exclude: record nothing for it until
                        // the URL arrives or URL_GRACE passes (then only title rules
                        // can apply, as documented for browsers without the extension).
                        // Later titles are hidden until they have been shown as long.
                        let needs_url = config.browser.enabled
                            && browser::is_browser_app(&info.app)
                            && raw_url.is_empty()
                            && privacy_filter.has_url_rules();
                        let url_check = check_url_wait(
                            &mut url_wait,
                            &info.app,
                            &info.title,
                            needs_url,
                            Instant::now(),
                            URL_GRACE,
                        );
                        if url_check == UrlCheck::Hold {
                            debug!("Browser URL not verified yet; holding the event");
                            if let Ok(mut state) = shared.lock() {
                                state.enriched_data = None;
                                state.enriched_window_key = None;
                            }
                            continue;
                        }

                        // Privacy filter on raw inputs. From here on only `safe`
                        // values are recorded or used for derivation.
                        let mut safe = match privacy_filter.evaluate(
                            &info.app,
                            &info.title,
                            &raw_tab_title,
                            &raw_url,
                            &raw_domain,
                        ) {
                            privacy::Decision::Exclude => {
                                debug!("Event excluded by privacy filter");
                                if let Ok(mut state) = shared.lock() {
                                    state.enriched_data = None;
                                    state.enriched_window_key = None;
                                }
                                continue;
                            }
                            privacy::Decision::Allow(a) => a,
                        };
                        drop((raw_tab_title, raw_url, raw_domain));
                        if url_check == UrlCheck::HideTitle {
                            safe.redact_title();
                        }
                        let redacted = safe.is_redacted();
                        // The window title used for derivation: the AX title when
                        // nothing matched, else empty.
                        let derive_window_title: &str =
                            if redacted { "" } else { &info.title };
                        let effective_title = safe.derivable_title().to_string();
                        let url = safe.url.clone();
                        let domain = safe.domain.clone();

                        let mut data = serde_json::Map::new();
                        data.insert("app".into(), info.app.clone().into());
                        data.insert("title".into(), safe.title.clone().into());
                        if !url.is_empty() {
                            data.insert("url".into(), url.clone().into());
                            data.insert("domain".into(), domain.clone().into());
                        } else if safe.url_redacted {
                            data.insert("url".into(), privacy::REDACTED.into());
                            data.insert("domain".into(), privacy::REDACTED.into());
                        }

                        // Parse document context (only from an unredacted title)
                        if !redacted {
                            if let Some(doc) =
                                document::parse_document_context(&info.app, derive_window_title)
                            {
                                if let Some(f) = &doc.filename {
                                    data.insert("doc_file".into(), f.clone().into());
                                }
                                if let Some(p) = &doc.project {
                                    data.insert("doc_project".into(), p.clone().into());
                                }
                                if let Some(t) = &doc.doc_type {
                                    data.insert("doc_type".into(), t.clone().into());
                                }
                                if let Some(e) = &doc.extension {
                                    data.insert("doc_ext".into(), e.clone().into());
                                }
                            }
                        }

                        // Categorize from safe values only
                        let category = categorizer::categorize_with_url(
                            &info.app, &effective_title, &url, &domain,
                        );
                        data.insert("category".into(), category.into());

                        if !redacted {
                            // Extract IT client/tenant from known management tool URLs
                            if let Some((client_name, tool)) =
                                categorizer::extract_it_client(&url, &domain, &effective_title)
                            {
                                data.insert("it_client".into(), client_name.into());
                                data.insert("it_tool".into(), tool.into());
                            }

                            // Extract remote host for RDP/remote desktop sessions
                            if let Some(host) =
                                categorizer::extract_remote_host(&info.app, &effective_title)
                            {
                                data.insert("remote_host".into(), host.into());
                            }

                            // IDE data merge (before AI detection — provides terminal
                            // context). Skipped on redaction: it carries file paths.
                            if let Some(ide_data) = ide_merger.get_ide_data(&client, &info.app)
                            {
                                // IDE fields carry full paths the title rules never saw.
                                let sensitive = ide_data.fields.values().any(|v| {
                                    v.as_str().is_some_and(|s| privacy_filter.is_sensitive_text(s))
                                });
                                if !sensitive {
                                    for (k, v) in ide_data.fields {
                                        data.insert(k, v);
                                    }
                                }
                            }
                        }

                        // Detect AI assistant from title or IDE terminal name
                        let title_lower = derive_window_title.to_lowercase();
                        let ide_terminal = data
                            .get("ide_active_terminal")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        // Claude Code sets VS Code terminal name to its version (e.g., "2.1.69")
                        // With cwd enrichment it becomes "2.1.69 cent" — check first word
                        let term_name = ide_terminal.split_whitespace().next().unwrap_or("");
                        let is_claude_terminal = !term_name.is_empty()
                            && term_name.contains('.')
                            && term_name
                                .chars()
                                .all(|c| c.is_ascii_digit() || c == '.');

                        if title_lower.contains("claude") || is_claude_terminal {
                            data.insert("ai_assistant".into(), "claude_code".into());
                        } else if title_lower.contains("copilot") {
                            data.insert("ai_assistant".into(), "github_copilot".into());
                        } else if title_lower.contains("aider") {
                            data.insert("ai_assistant".into(), "aider".into());
                        } else if info.app.to_lowercase().contains("cursor") {
                            data.insert("ai_assistant".into(), "cursor".into());
                        }

                        // Meeting detection
                        if config.meeting.enabled {
                            let m = meeting_detector.detect(
                                &info.app,
                                derive_window_title,
                                &url,
                                config.meeting.detect_subprocess,
                            );
                            if m.in_meeting {
                                data.insert("in_meeting".into(), true.into());
                                data.insert("meeting_app".into(), m.platform.into());
                                if m.camera_active {
                                    data.insert("camera_active".into(), true.into());
                                }
                                if m.mic_active {
                                    data.insert("mic_active".into(), true.into());
                                }
                            }
                        }

                        // Recent file activity
                        if let (false, Some(ft)) = (redacted, file_tracker.as_ref()) {
                            if let Ok(tracker) = ft.lock() {
                                let mut files = tracker.get_recent_files(5);
                                files.retain(|f| !privacy_filter.is_sensitive_text(&f.path));
                                if !files.is_empty() {
                                    let file_list: Vec<serde_json::Value> = files
                                        .iter()
                                        .map(|f| {
                                            serde_json::json!({
                                                "path": f.path,
                                                "action": f.action,
                                            })
                                        })
                                        .collect();
                                    data.insert("recent_files".into(), file_list.into());
                                }
                            }
                        }

                        // OCR capture — focused window only for better accuracy
                        // Skipped when anything was redacted, when the window id is
                        // unknown (never fall back to a full-screen capture), and
                        // when focus moved since the privacy check.
                        // A browser page with no verified URL cannot be checked
                        // against exclude_urls, so it is not captured either.
                        let unverified_browser_page = browser::is_browser_app(&info.app)
                            && safe.url.is_empty()
                            && !config.privacy.exclude_urls.is_empty();
                        // User away: no OCR and no snapshots, like the main
                        // bucket's heartbeats. A call counts as present, since
                        // people listen without touching the keyboard.
                        let away =
                            idle_detector.is_idle() && !data.contains_key("in_meeting");
                        let ocr_target = if away || redacted || unverified_browser_page {
                            None
                        } else {
                            ocr_engine.as_mut().and_then(|engine| {
                                let still_same = window::get_current_window()
                                    .map(|w| w.app == info.app && w.title == info.title)
                                    .unwrap_or(false);
                                if !still_same {
                                    return None;
                                }
                                let wid = window::window_id_for(&info)?;
                                Some((engine, wid))
                            })
                        };
                        if let Some((engine, wid)) = ocr_target {
                            debug!("OCR window_id={} for {}", wid, info.app);
                            if let Some(raw_ocr) = engine.capture_and_ocr_window(Some(wid)) {
                                let full_text = privacy_filter.scrub_text(&raw_ocr.full_text);
                                drop(raw_ocr.full_text);
                                let keywords = privacy_filter.scrub_keywords(&raw_ocr.keywords);
                                if !keywords.is_empty() {
                                    let kw: Vec<serde_json::Value> =
                                        keywords.into_iter().map(Into::into).collect();
                                    data.insert("ocr_keywords".into(), kw.into());
                                }
                                // Run LLM summarization with app context.
                                // Cache by (app, title, content_hash) so repeated
                                // cycles on unchanged windows skip the expensive
                                // Ollama call and reuse the last summary.
                                if let Some(ref llm) = _llm_client {
                                    llm_cache.evict_if_needed();
                                    let content_hash = llm_cache::LlmCache::hash_content(
                                        &full_text,
                                    );

                                    let summary = if let Some(cached) =
                                        llm_cache.get(&info.app, &effective_title, content_hash)
                                    {
                                        debug!("LLM cache hit for {}", info.app);
                                        Some(cached)
                                    } else if let Some(fresh) = llm.summarize_ocr_with_context(
                                        &full_text,
                                        &info.app,
                                        &effective_title,
                                    ) {
                                        llm_cache.insert(
                                            &info.app,
                                            &effective_title,
                                            content_hash,
                                            fresh.clone(),
                                        );
                                        Some(fresh)
                                    } else {
                                        None
                                    };

                                    if let Some(summary) = summary {
                                        insert_llm_fields(&mut data, summary, &privacy_filter);
                                    }
                                }
                            }
                        }

                        // OS events (flush recent)
                        // While away nothing is sent, so leave them queued.
                        let mut os_events = if away {
                            Vec::new()
                        } else {
                            os_listener.flush_events()
                        };
                        os_events.retain(|e| {
                            e.app_name
                                .as_deref()
                                .is_none_or(|a| !privacy_filter.is_excluded_app(a))
                        });
                        if !os_events.is_empty() {
                            let events_json: Vec<serde_json::Value> = os_events
                                .iter()
                                .map(|e| {
                                    serde_json::json!({
                                        "type": e.event_type,
                                        "app": e.app_name,
                                    })
                                })
                                .collect();
                            data.insert("os_events".into(), events_json.into());
                        }

                        // Separate volatile fields (OCR, files, OS events) from stable data.
                        // Heartbeat thread only sends stable fields so aw-server can pulse-merge.
                        let mut volatile = split_volatile(&mut data);

                        // Send volatile data to snapshot bucket (once per enrichment cycle)
                        if !away && !volatile.is_empty() {
                            volatile.insert("app".into(), info.app.clone().into());
                            volatile.insert("title".into(), safe.title.clone().into());
                            let snap_event = Event {
                                timestamp: Utc::now(),
                                duration: 0.0,
                                data: volatile,
                            };
                            let snap_pulse = config.watcher.poll_time + 1.0;
                            if let Err(e) = client.heartbeat(&snapshot_bucket_id, &snap_event, snap_pulse) {
                                debug!("Snapshot heartbeat failed: {e}");
                            }
                        }

                        // Store stable enriched state for heartbeat merging
                        let wkey = (info.app.clone(), info.title.clone());
                        if let Ok(mut state) = shared.lock() {
                            state.enriched_data = Some(data);
                            state.enriched_window_key = Some(wkey);
                        }

                        debug!(
                            "Enriched: {} - {}",
                            info.app,
                            truncate_chars(&safe.title, 50)
                        );
                    }
                }
                info!("Enrichment thread stopped");
            })
            .expect("Failed to spawn enrichment thread")
    };

    // ── Heartbeat thread ─────────────────────────────────────────────────
    let heartbeat_handle = {
        let running = running.clone();
        let client = client.clone();
        let shared = shared.clone();
        let window_changed = window_changed.clone();
        let bucket_id = bucket_id.clone();
        let config = config.clone();

        thread::Builder::new()
            .name("heartbeat".into())
            .spawn(move || {
                info!("Heartbeat thread started ({}s interval)", config.watcher.heartbeat_interval);
                let mut last_window: Option<(String, String)> = None;
                let mut churn = TitleChurn::default();
                let mut idle_detector = idle::IdleDetector::new(config.smart_capture.idle_threshold);
                let sleep_ms = (config.watcher.heartbeat_interval * 1000.0) as u64;
                let pulsetime = config.watcher.pulsetime;
                let privacy_filter = privacy::PrivacyFilter::new(&config.privacy);

                while running.load(Ordering::SeqCst) {
                    // Check idle
                    if idle_detector.is_idle() {
                        debug!("User idle, skipping heartbeat");
                        thread::sleep(Duration::from_millis(sleep_ms));
                        continue;
                    }

                    let window = match window::get_current_window() {
                        Some(w) => w,
                        None => {
                            // No focused window (screen locked, loginwindow, etc.)
                            // Skip heartbeat — don't pollute timeline with "unknown" events
                            debug!("No focused window, skipping heartbeat");
                            last_window = None;
                            thread::sleep(Duration::from_millis(sleep_ms));
                            continue;
                        }
                    };

                    let current_key = (window.app.clone(), window.title.clone());

                    // Check for window change
                    let changed = last_window.as_ref() != Some(&current_key);
                    if changed {
                        window_changed.store(true, Ordering::SeqCst);
                        // Raw title is unfiltered here: log only the app.
                        debug!("Window changed: {}", window.app);
                    }

                    // Build event data — prefer enriched state, then wait for it.
                    // On window change we DON'T send quick_enriched_data because its
                    // field set differs from the enriched version, making them
                    // un-mergeable by aw-server. Instead, we skip until the enrichment
                    // thread provides the first heartbeat for this window.
                    let mut data = if let Ok(state) = shared.lock() {
                        let Some(enriched) = churn.data_for(&state, &current_key) else {
                            // Not processed yet, held or excluded: skip the
                            // heartbeat. Release the lock before sleeping.
                            drop(state);
                            debug!("Waiting for enrichment data for {}", window.app);
                            last_window = Some(current_key);
                            thread::sleep(Duration::from_millis(sleep_ms));
                            continue;
                        };
                        enriched
                    } else {
                        // Mutex poisoned — use quick data as last resort
                        quick_enriched_data(&window)
                    };

                    // The heartbeat path can run before enrichment completes. Apply the
                    // same privacy policy here so that fast/basic events cannot bypass it.
                    if !privacy_filter.apply_to_event(&mut data) {
                        last_window = Some(current_key);
                        thread::sleep(Duration::from_millis(sleep_ms));
                        continue;
                    }

                    let event = Event {
                        timestamp: Utc::now(),
                        duration: 0.0,
                        data,
                    };

                    if let Err(e) = client.heartbeat(&bucket_id, &event, pulsetime) {
                        warn!("Heartbeat failed: {e}");
                    }

                    last_window = Some(current_key);
                    thread::sleep(Duration::from_millis(sleep_ms));
                }

                info!("Heartbeat thread stopped");
            })
            .expect("Failed to spawn heartbeat thread")
    };

    // Main thread waits for stop signal
    while running.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(500));
    }

    info!("Waiting for threads to finish...");
    let _ = heartbeat_handle.join();
    let _ = enrichment_handle.join();
    info!("{WATCHER_NAME} stopped");
}

/// Flatten a JSON value to a string for AW UI display.
/// Arrays become comma-separated strings; objects become "key: value" pairs.
fn flatten_value(key: &str, v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr
                .into_iter()
                .map(|item| match item {
                    serde_json::Value::String(s) => s,
                    serde_json::Value::Object(obj) => {
                        // recent_files: [{action, path}] → "path (action)"
                        if key == "recent_files" {
                            let path = obj.get("path").and_then(|v| v.as_str()).unwrap_or("");
                            let action = obj.get("action").and_then(|v| v.as_str()).unwrap_or("");
                            if !action.is_empty() {
                                format!("{path} ({action})")
                            } else {
                                path.to_string()
                            }
                        // os_events: [{type, app}] → "type: app"
                        } else if key == "os_events" {
                            let etype = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            let app = obj.get("app").and_then(|v| v.as_str()).unwrap_or("");
                            if !app.is_empty() {
                                format!("{etype}: {app}")
                            } else {
                                etype.to_string()
                            }
                        } else {
                            serde_json::to_string(&serde_json::Value::Object(obj))
                                .unwrap_or_default()
                        }
                    }
                    other => other.to_string(),
                })
                .collect();
            parts.join(", ").into()
        }
        other => other,
    }
}

/// A browser in front whose URL is not verified yet.
struct UrlWait {
    app: String,
    since: Instant,
    title: String,
    title_since: Instant,
}

#[derive(Debug, PartialEq)]
enum UrlCheck {
    /// Record normally: the URL is verified, or won't be.
    Record,
    /// Record nothing yet.
    Hold,
    /// Record the browser, but not the title.
    HideTitle,
}

/// What to do with a browser window whose URL is not verified yet. Nothing is
/// recorded for the first `grace`. After that a title is recorded once it has
/// been shown for `grace` itself; a newer one (another tab, or a title that
/// keeps changing) is hidden, so its time counts without naming a page that
/// `exclude_urls` might match. Another app or a verified URL starts over.
fn check_url_wait(
    wait: &mut Option<UrlWait>,
    app: &str,
    title: &str,
    needs_url: bool,
    now: Instant,
    grace: Duration,
) -> UrlCheck {
    if !needs_url {
        *wait = None;
        return UrlCheck::Record;
    }
    if !wait.as_ref().is_some_and(|w| w.app == app) {
        *wait = None;
    }
    let w = wait.get_or_insert_with(|| UrlWait {
        app: app.to_string(),
        since: now,
        title: title.to_string(),
        title_since: now,
    });
    if w.title != title {
        w.title = title.to_string();
        w.title_since = now;
    }
    if now.duration_since(w.since) < grace {
        UrlCheck::Hold
    } else if now.duration_since(w.title_since) < grace {
        UrlCheck::HideTitle
    } else {
        UrlCheck::Record
    }
}

/// Keeps time counting for a window whose title changes faster than it can be
/// enriched (a countdown), which would otherwise never match its own data.
#[derive(Default)]
struct TitleChurn {
    title: String,
    /// Title changes since the title last stayed put.
    changes: u32,
    /// Heartbeats in a row with the same title.
    stable: u32,
    beats: u32,
    sent: Option<EnrichedData>,
}

type EnrichedData = serde_json::Map<String, serde_json::Value>;

impl TitleChurn {
    /// Changes before a title counts as churning rather than a few switched
    /// tabs. A window waiting for slow enrichment has one change only.
    const START: u32 = 5;
    /// Unchanged heartbeats that end the churn.
    const STABLE: u32 = 3;
    /// Refresh the reused data this often, so it can't outlive its page long.
    const REFRESH: u32 = 30;

    /// Data for this heartbeat, or `None` to skip it. Only data the privacy
    /// filter released is ever returned; a held or excluded window has none.
    fn data_for(&mut self, state: &SharedState, current: &(String, String)) -> Option<EnrichedData> {
        let (Some(data), Some(key)) = (&state.enriched_data, &state.enriched_window_key) else {
            *self = Self::default();
            return None;
        };
        if key.0 != current.0 {
            *self = Self::default();
            return None;
        }
        if self.title == current.1 {
            self.stable += 1;
        } else {
            self.title = current.1.clone();
            self.changes += 1;
            self.stable = 0;
        }
        if self.stable >= Self::STABLE {
            self.changes = 0;
        }
        if self.changes < Self::START {
            self.sent = None;
            self.beats = 0;
            return (key == current).then(|| data.clone());
        }
        // A page turning redacted (or back) is another page: switch at once.
        let redacted = |d: &EnrichedData| {
            ["title", "url"]
                .iter()
                .any(|k| d.get(*k).and_then(|v| v.as_str()) == Some(privacy::REDACTED))
        };
        if self.beats.is_multiple_of(Self::REFRESH)
            || self.sent.as_ref().map(redacted) != Some(redacted(data))
        {
            self.sent = Some(data.clone());
        }
        self.beats += 1;
        self.sent.clone()
    }
}

/// First `max` characters of `s` (byte slicing panics inside multi-byte chars).
fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Build event data with cheap enrichment (no network/OCR).
/// Callers must run `PrivacyFilter::apply_to_event` on the result.
/// Includes category and document context so the first heartbeat after
/// a window change has enough fields to merge with later enriched heartbeats.
fn quick_enriched_data(window: &WindowInfo) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    m.insert("app".into(), window.app.clone().into());
    m.insert("title".into(), window.title.clone().into());

    // Document context (pure string parsing, no I/O)
    if let Some(doc) = document::parse_document_context(&window.app, &window.title) {
        if let Some(f) = &doc.filename {
            m.insert("doc_file".into(), f.clone().into());
        }
        if let Some(p) = &doc.project {
            m.insert("doc_project".into(), p.clone().into());
        }
        if let Some(t) = &doc.doc_type {
            m.insert("doc_type".into(), t.clone().into());
        }
        if let Some(e) = &doc.extension {
            m.insert("doc_ext".into(), e.clone().into());
        }
    }

    // Category (pure function)
    let category = categorizer::categorize_with_url(&window.app, &window.title, "", "");
    m.insert("category".into(), category.into());

    m
}

/// Check macOS Accessibility permission and prompt the user if not granted.
/// Returns true if permission is already granted.
#[cfg(target_os = "macos")]
fn check_accessibility_permission() -> bool {
    use std::ffi::c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFBooleanTrue: *const c_void;
    }

    extern "C" {
        // This key is in ApplicationServices but we need to reference it directly
        static kAXTrustedCheckOptionPrompt: *const c_void;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    }

    unsafe {
        // Quick check first — avoid showing the prompt if already trusted
        if AXIsProcessTrusted() {
            info!("Accessibility permission: granted");
            return true;
        }

        // Not trusted — show the system prompt
        info!("Accessibility permission: not granted, requesting...");
        let keys = [kAXTrustedCheckOptionPrompt];
        let values = [kCFBooleanTrue];
        let options = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const c_void,
        );

        let trusted = AXIsProcessTrustedWithOptions(options);
        CFRelease(options);
        trusted
    }
}

#[cfg(test)]
mod hold_tests {
    use super::*;

    #[test]
    fn holds_until_grace_then_releases() {
        let g = Duration::from_secs(10);
        let t0 = Instant::now();
        let mut w = None;
        let mut at = |s, title| {
            check_url_wait(&mut w, "Chrome", title, true, t0 + Duration::from_secs(s), g)
        };
        assert_eq!(at(0, "A"), UrlCheck::Hold);
        assert_eq!(at(9, "A"), UrlCheck::Hold);
        assert_eq!(at(10, "A"), UrlCheck::Record);
        // Another tab after the release: its title stays hidden for `grace`.
        assert_eq!(at(30, "Bank"), UrlCheck::HideTitle);
        assert_eq!(at(39, "Bank"), UrlCheck::HideTitle);
        assert_eq!(at(40, "Bank"), UrlCheck::Record);
    }

    #[test]
    fn changing_title_is_recorded_without_its_title() {
        let g = Duration::from_secs(10);
        let t0 = Instant::now();
        let mut w = None;
        for s in 0..60 {
            let got = check_url_wait(
                &mut w, "Chrome", &format!("{s} left"), true, t0 + Duration::from_secs(s), g,
            );
            let want = if s < 10 { UrlCheck::Hold } else { UrlCheck::HideTitle };
            assert_eq!(got, want, "second {s}");
        }
    }

    #[test]
    fn verified_url_or_other_app_restarts_the_clock() {
        let g = Duration::from_secs(10);
        let t0 = Instant::now();
        let mut w = None;
        let mut at = |s, app, needs| {
            check_url_wait(&mut w, app, "A", needs, t0 + Duration::from_secs(s), g)
        };
        assert_eq!(at(0, "Chrome", true), UrlCheck::Hold);
        assert_eq!(at(20, "Chrome", false), UrlCheck::Record);
        assert_eq!(at(21, "Chrome", true), UrlCheck::Hold);
        assert_eq!(at(40, "Safari", true), UrlCheck::Hold);
    }

    fn state(app: &str, title: &str) -> SharedState {
        let mut data = EnrichedData::new();
        data.insert("title".into(), title.into());
        SharedState {
            enriched_data: Some(data),
            enriched_window_key: Some((app.into(), title.into())),
        }
    }

    #[test]
    fn countdown_title_keeps_counting() {
        let mut churn = TitleChurn::default();
        let mut sent = Vec::new();
        // Enrichment is always one title behind the window.
        for s in 1..=20 {
            let st = state("Chrome", &format!("{}", s - 1));
            sent.push(churn.data_for(&st, &("Chrome".into(), format!("{s}"))));
        }
        assert_eq!(sent.iter().flatten().count(), 16);
        // The same data each time, so the server merges it into one event.
        assert!(sent[4..].iter().all(|d| d == &sent[4]));

        // Every 2 s: each title is matched once, and still merges.
        let mut churn = TitleChurn::default();
        let sent: Vec<_> = (0..40)
            .map(|s| {
                let st = state("Chrome", &format!("{}", (s + 1) / 2));
                churn.data_for(&st, &("Chrome".into(), format!("{}", s / 2 + 1)))
            })
            .collect();
        // Fifth change at beat 8, refreshed REFRESH beats later.
        let refresh = 8 + TitleChurn::REFRESH as usize;
        assert!(sent[8..refresh].iter().all(|d| d.is_some() && d == &sent[8]));
        assert!(sent[refresh].is_some() && sent[refresh] != sent[8]);
    }

    #[test]
    fn slow_enrichment_does_not_credit_the_previous_tab() {
        let mut churn = TitleChurn::default();
        let a = state("Chrome", "A");
        assert!(churn.data_for(&a, &("Chrome".into(), "A".into())).is_some());
        // Enrichment is stuck on A while the user reads B.
        for _ in 0..20 {
            assert!(churn.data_for(&a, &("Chrome".into(), "B".into())).is_none());
        }
    }

    #[test]
    fn churn_never_covers_a_hold_or_another_app() {
        let mut churn = TitleChurn::default();
        let st = state("Chrome", "old");
        for s in 0..8 {
            churn.data_for(&st, &("Chrome".into(), format!("{s}")));
        }
        assert!(churn.sent.is_some());
        // Redacted data replaces the reused data at once.
        let hidden = state("Chrome", privacy::REDACTED);
        let got = churn.data_for(&hidden, &("Chrome".into(), "9".into()));
        assert_eq!(got, hidden.enriched_data);
        let held = SharedState { enriched_data: None, enriched_window_key: None };
        assert!(churn.data_for(&held, &("Chrome".into(), "bank".into())).is_none());
        assert!(churn.data_for(&st, &("Safari".into(), "x".into())).is_none());
        // A plain switch waits for its own data, then uses it.
        assert!(churn.data_for(&st, &("Chrome".into(), "new".into())).is_none());
        let st = state("Chrome", "new");
        assert_eq!(churn.data_for(&st, &("Chrome".into(), "new".into())), st.enriched_data);
    }
}

#[cfg(test)]
mod ai_suggested_tests {
    use super::*;

    fn filter() -> privacy::PrivacyFilter {
        privacy::PrivacyFilter::new(&config::PrivacyConfig::default())
    }

    fn inserted(summary: Option<&str>, client: Option<&str>, project: Option<&str>) -> EnrichedData {
        let mut data = EnrichedData::new();
        let summary = llm::LlmSummary {
            keywords: Vec::new(),
            client: client.map(String::from),
            project: project.map(String::from),
            summary: summary.map(String::from),
        };
        insert_llm_fields(&mut data, summary, &filter());
        data
    }

    fn all_three() -> EnrichedData {
        inserted(Some("Form for 123-45-6789"), Some("Acme"), Some("Website"))
    }

    #[test]
    fn marks_every_inserted_field() {
        let data = all_three();
        assert_eq!(data["ocr_summary"], "Form for [SSN]");
        assert_eq!(data["ocr_client"], "Acme");
        assert_eq!(data["ocr_project"], "Website");
        assert_eq!(
            data["ai_suggested"],
            serde_json::json!(["ocr_summary", "ocr_client", "ocr_project"])
        );
        assert!(!data.contains_key("client"));
        assert_eq!(data.len(), 4);
    }

    #[test]
    fn lists_only_what_was_inserted() {
        let data = inserted(None, Some("Acme"), None);
        assert_eq!(data["ai_suggested"], serde_json::json!(["ocr_client"]));
        assert_eq!(data.len(), 2);
    }

    #[test]
    fn no_ai_fields_no_mark() {
        assert!(inserted(None, None, None).is_empty());
    }

    #[test]
    fn marked_names_are_volatile_and_derived() {
        let data = all_three();
        let listed = data["ai_suggested"].as_array().expect("a list of names");
        let names = listed.iter().filter_map(|v| v.as_str()).chain(["ai_suggested"]);
        for name in names {
            assert!(VOLATILE_KEYS.contains(&name), "{name} not volatile");
            assert!(privacy::DERIVED_KEYS.contains(&name), "{name} not derived");
        }
    }

    #[test]
    fn redaction_removes_the_mark() {
        let mut data = all_three();
        data.insert("app".into(), "Code".into());
        data.insert("title".into(), "secret.txt - Code".into());
        assert!(filter().apply_to_event(&mut data));
        assert_eq!(data["title"], privacy::REDACTED);
        assert!(!data.contains_key("ai_suggested"));
    }

    #[test]
    fn ai_fields_go_only_to_the_snapshot() {
        let mut data = all_three();
        data.insert("app".into(), "Code".into());
        let snapshot = split_volatile(&mut data);
        assert_eq!(data.len(), 1);
        assert_eq!(data["app"], "Code");
        assert_eq!(snapshot.len(), 4);
        assert_eq!(snapshot["ocr_summary"], "Form for [SSN]");
        assert_eq!(snapshot["ocr_client"], "Acme");
        assert_eq!(snapshot["ocr_project"], "Website");
        assert_eq!(snapshot["ai_suggested"], "ocr_summary, ocr_client, ocr_project");
    }
}
