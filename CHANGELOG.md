# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- Snapshot records with AI-written fields (`ocr_summary`, `ocr_client`, `ocr_project`) now name them in `ai_suggested`. Records saved earlier are not changed.

### Changed
- With rustup, building from source uses Rust 1.101.0 (`rust-watcher/rust-toolchain.toml`). Rust 1.91 is still the oldest version that works.

## [1.1.2] - 2026-12-27

### Changed
- Ollama is asked for a context size of 8192 instead of 2048, so apps that use the same model with that size share one loaded copy. A loaded model needs somewhat more memory.
- Building from source needs Rust 1.91 or later (`notify` 9).
- The remaining libraries are updated. The HTTP client is built without TLS: the watcher only talks to aw-server and Ollama on the same computer.

### Fixed
- After a failed or timed-out Ollama request, the watcher pauses its requests for 30 s, doubling up to 10 min until one succeeds. Snapshots are still recorded, without a new summary. Before, it retried at the next snapshot, which could keep a busy machine loading the model without ever finishing.

### Security
- Requests to aw-server and Ollama never go through a proxy. Before, they could, including screen text and the aw-server API key, if `HTTP_PROXY` or `ALL_PROXY` was set without a `NO_PROXY` exception, or if a proxy was set in the macOS or Windows system settings.
- Updated the libraries with published security warnings, among them `openssl` (Linux builds), `rustls-webpki`, `serde_json`, `h2` and `url`. None of the high-severity ones could be reached in 1.1.1.

## [1.1.1] - 2026-12-26

### Fixed
- Snapshots and OCR stop while the user is idle, as the main bucket already did; they continue during a call.
- With `exclude_urls` rules, a browser page is held back for up to 10 s until aw-watcher-web reports its URL, so an excluded page isn't recorded while the extension lags. If no URL comes, later titles are hidden until they have been open for 10 s.
- A browser window only takes the URL of the tab it shows: the previous tab's URL was accepted when its title was part of the new one. With several browsers, the matching one is used; if two show the same title and one is on an excluded page, the window is redacted.
- Time on a page whose title changes every second or two is recorded.
- Windows: browsers are recognised (`chrome.exe`, `msedge.exe`…), so URLs and `exclude_urls` work; an unreadable window is no longer reported as a locked screen.
- Windows: the watcher compiles again, reads app names with limited process access, and skips windows whose program can't be identified.
- `install.bat`: the fallback install folder is used correctly, and the bucket migration leaves the snapshot bucket alone.
- `install.sh` stops only processes named exactly `aw-server-rust`.

## [1.1.0] - 2026-12-18

### Added
- Sends the aw-server API key (ActivityWatch 0.14 optional auth), read from the local aw-server-rust config; `AW_API_KEY` overrides.
- README: joining the two buckets with `merge_subwatcher_fields`, and running under the aw-tauri app.

### Changed
- **Meeting detection uses the microphone owner** (macOS 14.2+): Core Audio's per-process input state names the call app, so calls are detected whatever window is focused, browser calls included. Music playback, background apps and dictation/assistant apps no longer count; 15 s start / 30 s end smoothing.
- `audio_active` is replaced by `mic_active` (the call app holds the microphone).
- Camera detection via CoreMediaIO works on Apple Silicon.
- Privacy: the filter runs once on raw inputs and every field is derived from the filtered values; OCR text, keywords and LLM output are scrubbed; OCR never falls back to full-screen capture. Contributed in part by Brandon Price (#2).

### Fixed
- README described features that were not implemented (#1).
- Crash when logging window titles with multi-byte characters.
- OCR captures exactly the window the privacy filter checked, and nothing when it cannot be identified.
- Window titles were empty when no window-server connection had been opened yet.
- Server errors are logged with the server's message; heartbeats the server would reject are not sent.
- Installer config and docs match the current privacy defaults and features.

## [1.0.0] - 2026-04-14

### Changed
- **Complete rewrite in Rust** — native binary replaces the Python package. ~6.5MB, no runtime dependencies.
- **LLM model: gemma4:e2b** — benchmarked at 85 tok/s, 3.9s average. Replaces gemma3:1b/4b.
- **Config format: TOML** — replaces YAML. Config at `config.toml` instead of `config.yaml`.

### Added
- **Windows platform support** — window tracking via Win32 GetForegroundWindow, idle detection via GetLastInputInfo
- **Focused-window OCR** — captures only the active window via ScreenCaptureKit + Apple Vision, not the full screen
- **Dual-bucket architecture** — stable fields (app, title, category) go to main bucket for clean heartbeat merging; volatile fields (OCR, file activity) go to separate snapshot bucket
- **IDE data merging** — merges VS Code watcher data (file, project, language, terminal sessions)
- **AI assistant detection** — identifies Claude Code, GitHub Copilot, Aider, Cursor usage
- **IT client extraction** — detects client/tenant from Datto RMM, ConnectWise, NinjaOne, Autotask URLs
- **Remote desktop detection** — identifies RDP, TeamViewer, AnyDesk, Parallels sessions
- **OS event tracking** — app switch and system events (macOS polling, Windows events)
- **File activity tracking** — monitors recent file changes in watched directories
- **macOS and Windows installers** — interactive scripts that build, install, register with aw-qt, and optionally create auto-start services
- **Bucket type migration** — installer detects and fixes stale `enhanced_window` bucket type for existing installs

### Fixed
- **Heartbeat merging** — first heartbeat after window change now waits for enrichment data, preventing orphaned 0-1s events with mismatched field sets
- **pulsetime config** — now reads `pulsetime` from config instead of hardcoding `heartbeat_interval + 1.0`
- **Screen lock pollution** — skips heartbeats when no focused window is detected instead of recording `app: "unknown"` events
- **Snapshot bucket flattening** — arrays/objects in volatile data are flattened to strings for AW UI compatibility

### Removed
- Python package and all Python dependencies
- RAG/Qdrant integration (may return in a future release)
- Daily summary CLI (`--summary`)
- Retroactive reclassification CLI (`--reclassify`)
- Deep Accessibility API element querying (AXFocusedUIElement, parent chain breadcrumbs)
- Context-switch metrics (focus_duration, switches_last_hour, activity_pct)

## [0.1.0] - 2024-12-02

### Added
- Initial release
- Window tracking with rich metadata extraction
- OCR screen capture with multiple engine support:
  - Apple Vision (macOS) - Neural Engine accelerated
  - Windows OCR API (Windows) - Built-in, fast
  - RapidOCR - ONNX-based, cross-platform
  - Tesseract - Fallback option
- LLM-powered context extraction via Ollama:
  - Document name detection
  - Client code extraction
  - Project identification
  - URL and breadcrumb extraction
- Smart capture features:
  - Idle detection (macOS Quartz / Windows API)
  - OCR diff detection (skip unchanged content)
  - Adaptive polling (slower when idle)
  - Remote desktop detection with periodic capture
- Multi-monitor support
- Privacy controls:
  - App exclusions
  - Title pattern exclusions
  - Content redaction
- 150+ categorization rules
- RAG database integration (Qdrant) for client detection
- Browser extension for URL tracking
- Cross-platform support (macOS, Windows)
- Comprehensive documentation

### Supported Platforms
- macOS 11.0+ (Intel and Apple Silicon)
- Windows 10 (1903+) and Windows 11

### Dependencies
- Python 3.9+
- ActivityWatch
- Optional: Ollama for LLM enhancement
- Optional: Qdrant for RAG-based client detection
