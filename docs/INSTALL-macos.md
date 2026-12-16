# macOS Installation Guide

See [installer/macos/README.md](../installer/macos/README.md) for the current installation guide.

## Quick Install

```bash
cd installer/macos
./install.sh             # Build from source + install + register with aw-qt
./install.sh --service   # Also install launchd auto-start service
./install.sh --prebuilt  # Skip compilation, use existing binary
```

## Requirements

- **macOS 12+** (Monterey or later); meeting detection from the microphone owner needs **macOS 14.2+** (older systems fall back to window-title heuristics)
- **Rust toolchain** (1.75+) for building from source
- **ActivityWatch** installed and running

## Permissions

- **Accessibility** (required) — System Settings > Privacy & Security > Accessibility
- **Screen Recording** (required for OCR) — System Settings > Privacy & Security > Screen Recording
