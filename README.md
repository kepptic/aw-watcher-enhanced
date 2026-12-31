# aw-watcher-enhanced

[![License: MPL 2.0](https://img.shields.io/badge/License-MPL_2.0-brightgreen.svg)](https://opensource.org/licenses/MPL-2.0)
[![Rust](https://img.shields.io/badge/Rust-1.91+-orange.svg)](https://www.rust-lang.org/)
[![ActivityWatch](https://img.shields.io/badge/ActivityWatch-compatible-blue.svg)](https://activitywatch.net/)

A native Rust [ActivityWatch](https://activitywatch.net/) watcher that enriches window events with browser URL merging, meeting detection, OCR screen capture, LLM-powered context extraction, and automatic activity categorization. Drop-in replacement for `aw-watcher-window`.

## Features

### Core Enrichment
- **Window Tracking** — App name and window title via platform-native APIs (macOS Accessibility, Win32; Linux via xdotool, experimental)
- **Browser URL Merging** — Merges URL and domain from aw-watcher-web into browser events so you know exactly which page you were on
- **Document Context** — Parses file name, project, language, and doc type from IDE and editor window titles
- **Meeting Detection** — On macOS 14.2+, detects calls from which app is using the microphone (Core Audio), whatever window is focused: Teams, Zoom, WebEx, 8x8, Slack huddles, Discord, FaceTime, and browser calls (Google Meet, Teams web, …). Music playback and dictation/assistant apps (Claude, ChatGPT, Siri, Wispr, Superwhisper) don't count. Calls start after 15 s of mic use and end 30 s after release. Camera use via CoreMediaIO. Older macOS and Windows fall back to app/title heuristics
- **IDE Integration** — Merges VS Code watcher data (file, project, language, terminal sessions)
- **AI Assistant Detection** — Identifies Claude Code, GitHub Copilot, Aider, and Cursor usage
- **IT Client Extraction** — Detects client/tenant context from Datto RMM, ConnectWise, NinjaOne, Autotask URLs
- **Remote Desktop Detection** — Identifies RDP, TeamViewer, AnyDesk, Parallels, and other remote sessions

### Smart Capture
- **Focused-Window OCR** — Captures and OCRs only the focused window (not full screen) via CoreGraphics window capture + Apple Vision
- **LLM Summarization** — Local Ollama model extracts keywords, client, project, and summary from OCR text
- **Idle Detection** — Skips heartbeats when user is inactive (IOKit HID on macOS, GetLastInputInfo on Windows)
- **Dual-Bucket Architecture** — Stable fields (app, title, category) go to the main bucket for clean heartbeat merging; volatile fields (OCR, file activity) go to a separate snapshot bucket

### Analysis
- **Activity Categorization** — Automatically categorizes activities into a hierarchy (Work/Development/Coding, Communication/Email, etc.)
- **Privacy Controls** — Configurable app/title/URL exclusions, auto-excluded password managers, PII scrubbing of OCR text

## Installation

### macOS (installer script, recommended)

```bash
git clone https://github.com/kepptic/aw-watcher-enhanced.git
cd aw-watcher-enhanced/installer/macos
./install.sh             # Build from source + install + register with aw-qt
./install.sh --service   # Also install launchd auto-start service
./install.sh --prebuilt  # Skip compilation, use existing binary
```

The installer compiles the Rust binary, copies it to `/usr/local/bin` (with `sudo`), creates a default config if none exists, registers the watcher in `aw-qt.toml`, and writes an `uninstall.sh` next to itself. When upgrading from a version that created the bucket with the old `enhanced_window` type, it stops aw-server-rust briefly and changes that bucket's type to `currentwindow` directly in ActivityWatch's database (needs `sqlite3`). Restart ActivityWatch to activate.

### macOS (manual)

```bash
git clone https://github.com/kepptic/aw-watcher-enhanced.git
cd aw-watcher-enhanced/rust-watcher
cargo build --release
sudo mkdir -p /usr/local/bin   # may not exist on a fresh Apple Silicon Mac
sudo cp target/release/aw-watcher-enhanced /usr/local/bin/
aw-watcher-enhanced  # Run directly, or add to aw-qt.toml
```

Any folder on your `PATH` works instead, such as `/opt/homebrew/bin` with Homebrew (no `sudo` needed). aw-qt finds watchers on its `PATH`; if it doesn't start the watcher, check that the folder is there.

### With the Tauri app (aw-tauri)

ActivityWatch 0.14 also ships a Tauri desktop app. It finds `aw-*` binaries on its `PATH` plus `discovery_paths`; an app started from the Dock or at login does not see Homebrew's or `/usr/local/bin`, so list that folder. In `~/Library/Application Support/activitywatch/aw-tauri/config.toml`:

```toml
discovery_paths = ["/usr/local/bin"]   # or /opt/homebrew/bin

[autostart]
modules = ["aw-watcher-afk", "aw-watcher-enhanced"]
```

Its bundle id differs from the classic app (`net.activitywatch.tauri`), so macOS asks again for Accessibility and Screen Recording.

### Windows

```batch
git clone https://github.com/kepptic/aw-watcher-enhanced.git
cd aw-watcher-enhanced
installer\install.bat              REM Build + install
installer\install.bat --service    REM Also create startup task
installer\install.bat --prebuilt   REM Skip compilation
```

See [installer/macos/README.md](installer/macos/README.md) or [installer/README.md](installer/README.md) for detailed guides.

## Requirements

- **Rust toolchain** (1.91+) for building from source ([rustup.rs](https://rustup.rs)). With rustup, the build uses the exact version in `rust-watcher/rust-toolchain.toml` and downloads it if needed
- **ActivityWatch** running ([download](https://activitywatch.net/downloads/))
- **macOS 12+** (Monterey) or **Windows 10/11**

### Optional
- **Ollama** for LLM-powered OCR summarization ([download](https://ollama.ai/)) — default model: `gemma4:e2b`

## How It Works

Two threads run in parallel:

```
Heartbeat Thread (1s)              Enrichment Thread (5s)
─────────────────────              ──────────────────────
 get_current_window()               get_current_window()
 check idle state                   privacy filter
 merge enriched data ◄──────────── document context parsing
 send heartbeat ─────► aw-server    browser URL merge
                       (main        IDE data merge
                        bucket)     meeting detection
                                    OCR + LLM (if enabled)
                                    file activity tracking
                                    ────► aw-server
                                          (snapshot bucket)
```

The heartbeat thread fires every second with stable fields (app, title, category) so aw-server can merge them into continuous events. The enrichment thread runs every 5 seconds with the heavier processing (OCR, LLM, network lookups) and sends volatile data to a separate snapshot bucket.

## Event Data

Events are stored in the main bucket (`aw-watcher-enhanced_{hostname}`, type `currentwindow`) with stable, mergeable fields:

```json
{
  "timestamp": "2026-04-14T06:34:27Z",
  "duration": 107.1,
  "data": {
    "app": "Code",
    "title": "main.rs — aw-watcher-enhanced",
    "category": "Work/Development/Coding",
    "doc_file": "main.rs",
    "doc_project": "aw-watcher-enhanced",
    "doc_type": "code",
    "doc_ext": "rs"
  }
}
```

Volatile fields (OCR keywords, file activity, OS events) go to a separate snapshot bucket to avoid breaking heartbeat merging.

| Field | Source | Description |
|-------|--------|-------------|
| `app`, `title` | Window capture | Active application and window title |
| `category` | Rule engine | Activity category (Work/Development/Coding, etc.) |
| `doc_file`, `doc_project`, `doc_type`, `doc_ext` | Title parser | Parsed document context from window title |
| `url`, `domain` | aw-watcher-web merge | Browser URL data (when browser is active) |
| `in_meeting`, `meeting_app` | Meeting detector | Whether user is in a video/voice call, and which app |
| `mic_active`, `camera_active` | Meeting detector | The call app holds the microphone; a camera is streaming (only set during a meeting) |
| `ai_assistant` | AI detector | Claude Code, GitHub Copilot, Aider, or Cursor |
| `it_client`, `it_tool` | URL parser | Client/tenant from IT management tool URLs |
| `remote_host` | Title parser | Remote host from RDP/remote desktop sessions |
| `ide_file`, `ide_project`, `ide_language`, `ide_active_terminal` | VS Code watcher | IDE context merged from aw-watcher-vscode |
| `ocr_keywords` | OCR engine | Keywords from screen text (snapshot bucket) |
| `ocr_summary`, `ocr_client`, `ocr_project` | LLM (Ollama) | AI guesses at the context, from OCR text (snapshot bucket) |
| `ai_suggested` | LLM (Ollama) | Names of the fields in this record that are AI guesses, as comma-separated text (snapshot bucket) |

### Joining the two buckets in a query

aw-server-rust 0.14 adds `merge_subwatcher_fields(base, sub, keys)`, which splits base events at the sub-watcher's boundaries and copies the listed fields onto each slice. Use it to see snapshot fields on the main timeline, for example in the web UI's Query view:

```
base = query_bucket("aw-watcher-enhanced_<hostname>");
snap = query_bucket("aw-watcher-enhanced_snapshot_<hostname>");
RETURN = merge_subwatcher_fields(base, snap, ["ocr_summary", "ocr_keywords", "ai_suggested"]);
```

The optional fourth argument is `"base_wins"` (default) or `"sub_wins"` for fields present in both.

### Servers with an API key

ActivityWatch 0.14 can require an API key (`[auth] api_key` in aw-server-rust's `config.toml`). The watcher reads that key from the local server's config, the same way the official clients do, and sends it as `Authorization: Bearer <key>`. Set `AW_API_KEY` to override it.

## Command Line

```bash
aw-watcher-enhanced              # Normal mode
aw-watcher-enhanced --verbose    # Debug logging
aw-watcher-enhanced --no-ocr     # Skip OCR/LLM features
aw-watcher-enhanced --no-file-watch  # Skip file watching
aw-watcher-enhanced --testing    # Use testing server (port 5666)
```

## Configuration

Config file locations:
- **macOS**: `~/Library/Application Support/activitywatch/aw-watcher-enhanced/config.toml`
- **Windows**: `%LOCALAPPDATA%\activitywatch\aw-watcher-enhanced\config.toml`

```toml
[watcher]
heartbeat_interval = 1.0  # Heartbeat frequency (seconds)
poll_time = 5.0            # Enrichment capture frequency (seconds)
pulsetime = 6.0            # Server merge window (seconds)

[smart_capture]
idle_threshold = 60.0      # Seconds before skipping heartbeats
min_ocr_interval = 5.0     # Min seconds between OCR captures

[ocr]
enabled = true
max_keywords = 20

[llm]
enabled = true
model = "gemma4:e2b"       # Ollama model for OCR summarization
timeout = 10.0

[browser]
enabled = true

[meeting]
enabled = true
detect_subprocess = true

[privacy]
exclude_apps = ["1Password.exe", "KeePass.exe", "LastPass.exe", "Bitwarden.exe"]  # ".exe" is optional on macOS
exclude_titles = [".*[Pp]assword.*", ".*[Pp]rivate.*", ".*[Ss]ecret.*"]
exclude_urls = [".*bank.*", ".*paypal.*"]
redact_patterns = []       # OCR lines/keywords matching these are dropped
redact_emails = false
redact_phones = false
```

Other keys in the generated `config.toml` (`ocr.trigger`, `smart_capture.ocr_diff`, `remote_desktop_*`, `categorization.enabled`, etc.) are reserved and currently have no effect.

## OCR Engines

| Platform | Engine | Notes |
|----------|--------|-------|
| macOS | Apple Vision (CoreGraphics window capture) | Captures focused window only, Neural Engine accelerated |
| Windows | Not available | OCR and LLM summarization are macOS-only |

## Privacy & Security

- **100% Local Processing** - All OCR and LLM runs locally, no cloud APIs
- **Configurable Exclusions** - Exclude apps, titles, and URLs by pattern
- **Auto-Exclusions** - Password managers automatically excluded
- **Content Redaction** - SSNs and card numbers are always scrubbed from OCR text; emails and phone numbers when `redact_emails` / `redact_phones` are true; lines and keywords matching `redact_patterns` are dropped
- **Redacted Windows** - A title or URL matching `exclude_titles` / `exclude_urls` is recorded as `[REDACTED]`; OCR and every field derived from it (document, IT client, remote host, IDE) are skipped for that window; category and AI assistant use the app name only. Recent file paths and IDE fields matching `exclude_titles` are dropped
- **URL rules need aw-watcher-web** - `exclude_urls` can only match when the browser extension reports the focused tab. While a browser page's URL hasn't arrived yet, nothing is recorded for it for up to 10 s. After that (a browser without the extension, or a private window) only title rules apply, and each new title shows as `[REDACTED]` until it has been open for 10 s. The reported tab must match the window title, apart from the browser's name and its own labels ("Audio playing", tab group…); with a label the watcher doesn't know (or a single-tab Edge window on Windows with several profiles) the URL isn't recorded, but a page matching `exclude_urls` is still redacted
- **Unknown apps are skipped** - On Windows, a window whose program name can't be read is not recorded, since `exclude_apps` couldn't be checked

### Privacy

- **Records:** the focused app name and window title, browser URL/domain (merged from aw-watcher-web), fields derived from these (category, document, IT client, remote host, AI assistant), IDE context (merged from aw-watcher-vscode), meeting state, the names of apps you switch to, the last 5 created or modified file paths in `~/Documents`, `~/Desktop`, `~/Projects`, `~/Developer` and `~/Code`, and keywords, a short summary and a client/project name extracted from OCR of the focused window. It does not record keystrokes and does not store screenshots or raw OCR text.
- **Local only:** events go to your own ActivityWatch server at `127.0.0.1:5600`. If LLM summarization is enabled, the scrubbed OCR text, app name and title are sent to a local Ollama at `localhost:11434`. The watcher itself contacts no other server.
- **Stored in:** ActivityWatch buckets `aw-watcher-enhanced_<hostname>` and `aw-watcher-enhanced_snapshot_<hostname>`; config lives in `<config dir>/activitywatch/aw-watcher-enhanced/`.
- **Delete:** remove those buckets in the ActivityWatch web UI (Buckets, then delete), or `curl -X DELETE "http://127.0.0.1:5600/api/0/buckets/<bucket-id>?force=1"`.
- **Shared or work machines:** tell anyone whose activity is tracked (including other users of the machine) that this watcher is installed and what it records.

## Performance

On Apple Silicon (M1/M2/M3/M4):
- Native Rust binary, ~6.5MB
- OCR: ~100ms per capture (focused window only)
- LLM: ~2-4s per analysis with gemma4:e2b
- Memory: ~50-100MB
- CPU: <5% average

The watcher is designed to be lightweight:
- Heartbeats merge into continuous events via aw-server's pulse mechanism
- Skips heartbeats during screen lock (no "unknown" app pollution)
- Skips heartbeats while the user is idle; snapshots and OCR also stop, except during a call
- Volatile data (OCR, file activity) separated into snapshot bucket

## Contributing

Contributions are welcome! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## License

This project is licensed under the Mozilla Public License 2.0 - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

- [ActivityWatch](https://activitywatch.net/) — The open-source time tracking foundation
- [Ollama](https://ollama.ai/) — Local LLM inference

## Related Projects

- [aw-watcher-window](https://github.com/ActivityWatch/aw-watcher-window) — Standard window watcher (this project replaces it)
- [aw-watcher-afk](https://github.com/ActivityWatch/aw-watcher-afk) — AFK detection (still needed alongside this watcher)
- [aw-watcher-web](https://github.com/ActivityWatch/aw-watcher-web) — Browser extension for URL tracking (data merged by this watcher)
