# Contributing to aw-watcher-enhanced

Thank you for your interest in contributing to aw-watcher-enhanced! This document provides guidelines and information for contributors.

## Getting Started

### Development Setup

1. Fork the repository on GitHub
2. Clone your fork:
   ```bash
   git clone https://github.com/YOUR_USERNAME/aw-watcher-enhanced.git
   cd aw-watcher-enhanced
   ```

3. Install the Rust toolchain (1.75+):
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```

4. Build and run:
   ```bash
   cd rust-watcher
   cargo build
   cargo run -- --testing --verbose   # Uses test server on port 5666
   ```

### Running Tests

```bash
cd rust-watcher
cargo test              # Run all 55 tests
cargo test -- --nocapture  # With output
```

### Code Style

Standard Rust conventions:
- **rustfmt** for formatting
- **clippy** for linting

```bash
cargo fmt
cargo clippy
```

## How to Contribute

### Reporting Bugs

1. Check existing [issues](https://github.com/kepptic/aw-watcher-enhanced/issues) to avoid duplicates
2. Use the bug report template
3. Include:
   - OS and version
   - Python version
   - Steps to reproduce
   - Expected vs actual behavior
   - Relevant logs (with `--verbose` flag)

### Suggesting Features

1. Check existing issues and discussions
2. Open a new issue with the "feature request" label
3. Describe:
   - The problem you're trying to solve
   - Your proposed solution
   - Alternative solutions considered

### Pull Requests

1. Create a feature branch from `main`:
   ```bash
   git checkout -b feature/your-feature-name
   ```

2. Make your changes following our code style

3. Add tests for new functionality

4. Update documentation if needed

5. Run tests and linting:
   ```bash
   pytest
   black aw_watcher_enhanced
   ruff check aw_watcher_enhanced
   ```

6. Commit with clear messages:
   ```bash
   git commit -m "Add feature: description of what was added"
   ```

7. Push and create a pull request

### Commit Message Format

Use clear, descriptive commit messages:

```
<type>: <short summary>

<optional longer description>
```

Types:
- `feat`: New feature
- `fix`: Bug fix
- `docs`: Documentation changes
- `style`: Code style changes (formatting)
- `refactor`: Code refactoring
- `test`: Adding or updating tests
- `chore`: Maintenance tasks

Examples:
```
feat: Add RapidOCR support for Windows
fix: Handle empty OCR results gracefully
docs: Update Windows installation guide
```

## Project Structure

```
aw-watcher-enhanced/
├── rust-watcher/            # Rust binary (the watcher)
│   ├── src/
│   │   ├── main.rs          # Entry point, heartbeat + enrichment threads
│   │   ├── aw_client.rs     # ActivityWatch REST API client
│   │   ├── window.rs        # Window capture (macOS AX, Win32, X11)
│   │   ├── ocr.rs           # OCR via CoreGraphics capture + Apple Vision
│   │   ├── llm.rs           # Ollama LLM integration
│   │   ├── config.rs        # TOML configuration management
│   │   ├── categorizer.rs   # Activity categorization rules
│   │   ├── document.rs      # Document context from window titles
│   │   ├── browser.rs       # Browser URL merge from aw-watcher-web
│   │   ├── ide_merger.rs    # VS Code watcher data merge
│   │   ├── meeting.rs       # Meeting detection
│   │   ├── av_devices.rs    # Mic owner (Core Audio) + camera in use (CoreMediaIO)
│   │   ├── idle.rs          # Idle detection (IOKit, GetLastInputInfo)
│   │   ├── privacy.rs       # Privacy filtering and redaction
│   │   ├── file_tracker.rs  # File system activity monitoring
│   │   └── os_events.rs     # OS event tracking
│   ├── Cargo.toml
│   └── Cargo.lock
├── browser-extension/       # Chrome/Edge extension for URL tracking
├── installer/               # Platform installers (macOS, Windows)
├── docs/                    # Documentation
└── README.md
```

## Adding Platform Support

Each platform-specific module uses `#[cfg(target_os = "...")]` guards:

1. Add the platform implementation in the relevant module (e.g., `window.rs`, `idle.rs`)
2. Gate it with `#[cfg(target_os = "your_platform")]`
3. Add conditional dependencies in `Cargo.toml` with `[target.'cfg(...)'.dependencies]`
4. Create installation documentation in `installer/` or `docs/`
5. Add tests (platform-specific tests can return early on unsupported platforms)

## Code of Conduct

- Be respectful and inclusive
- Focus on constructive feedback
- Help newcomers learn
- Keep discussions on-topic

## Questions?

- Open a [Discussion](https://github.com/kepptic/aw-watcher-enhanced/discussions) for questions
- Check existing documentation first
- Tag maintainers if urgent

Thank you for contributing!
