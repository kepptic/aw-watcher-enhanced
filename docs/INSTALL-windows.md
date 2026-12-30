# Windows Installation Guide

See [installer/README.md](../installer/README.md) for the current installation guide.

## Quick Install

```batch
cd installer
install.bat              REM Build from source + install
install.bat --service    REM Also create startup task
install.bat --prebuilt   REM Skip compilation
```

## Requirements

- **Windows 10+**
- **Rust toolchain** (1.91+) for building from source ([rustup.rs](https://rustup.rs))
- **ActivityWatch** installed and running

## Features on Windows

- Window tracking (app name + title via Win32 GetForegroundWindow)
- Idle detection (GetLastInputInfo)
- Document context parsing from IDE titles
- Activity categorization
- Browser URL merge (with aw-watcher-web extension)
- Meeting detection (Zoom, Teams, 8x8, WebEx)
- Remote desktop detection

### Not yet available on Windows
- OCR screen capture (macOS only, uses Apple Vision)
- LLM summarization (depends on OCR)
