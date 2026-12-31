# DeskTray

[![Website & Downloads](https://img.shields.io/badge/Website-lnreddy--labs.github.io%2Fdesktray-10b981?style=flat-square)](https://lnreddy-labs.github.io/desktray/)
[![Latest Release](https://img.shields.io/github/v/release/lnreddy-labs/desktray?style=flat-square&label=Release)](https://github.com/lnreddy-labs/desktray/releases/latest)
[![CI & Release](https://img.shields.io/github/actions/workflow/status/lnreddy-labs/desktray/release.yml?branch=main&style=flat-square&label=CI)](https://github.com/lnreddy-labs/desktray/actions/workflows/release.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-22d3ee?style=flat-square)](LICENSE)

**100% local, tray-only Windows UI Automation (`UIA3`) & raw Chrome DevTools Protocol (`CDP`) actuation daemon in pure Rust with native MCP, REST, WebSocket, SSE, and HMAC Webhook APIs — the hands companion to [VoxTray](https://github.com/lnreddy-labs/voxtray) and [FrameTray](https://github.com/lnreddy-labs/frametray).**

- **Website & Downloads:** https://lnreddy-labs.github.io/desktray/
- **Releases & Checksums (`SHA256SUMS.txt`):** https://github.com/lnreddy-labs/desktray/releases/latest
- **Changelog:** [CHANGELOG.md](CHANGELOG.md)

| Daemon | Default Address | Role |
| :--- | :--- | :--- |
| **VoxTray** | `http://127.0.0.1:4829` | **Ears** — local dual-channel audio & TinyASR transcripts |
| **FrameTray** | `http://127.0.0.1:4830` | **Eyes** — DXGI/screen capture, dHash dedup, contact sheets & FFmpeg DVR |
| **DeskTray** | `http://127.0.0.1:4831` | **Hands** — UIA3 `@e` ref-graph, raw Chrome CDP `@w` ref-graph, `SendInput`, kill switch |
| **Any MCP Client** | stdio / HTTP | **Brain** — Claude Desktop, Cursor, VS Code, Copilot SDK, or custom orchestrators |

---

## Why DeskTray Exists

Background services (such as Windows Services running in Session 0) are isolated from your interactive desktop — they cannot read UIA trees, capture windows, or send clicks. DeskTray runs in your **user session** as a tiny headless tray daemon and exposes safe, structured MCP tools to any local or remote MCP client.

### New-Age Design Highlights

- **Ref-indexed Accessibility Graphs (Zero Raw HTML / Minimal Screenshots):**
  - Native Windows apps via `IUIAutomation` (UIA3): `@e1 Button("New Mail")`, `@e2 Edit("To")`, `@e5 Button("Send")`.
  - Chrome/Edge via **raw CDP WebSocket** (`tokio-tungstenite`, zero Playwright/Node bloat): `Accessibility.getFullAXTree` → `@w1..@wN`.
- **Hard Local Safety Envelope:**
  - `observe` (read-only), `confirm` *(default — gates risky labels like `send`, `delete`, `pay`, `submit`)*, `execute` (still enforces hard-blocked executables & blocked URL schemes).
  - Global **`Ctrl+Shift+F12` kill switch** cancels any in-flight action immediately and halts further mutations until reset.
- **Verify-After-Act Loop:**
  - Captures pre/post UIA tree SHA-256 hash **and** optionally queries **FrameTray** (`:4830`) for a visual screenshot verification frame (degrades gracefully if FrameTray is offline).
- **Dual-Transport Native MCP:**
  - Streamable HTTP: `POST/GET/DELETE http://127.0.0.1:4831/mcp`
  - Stdio standalone: `desktray mcp`
  - Stdio bridge to running daemon: `desktray mcp --bridge`
- **SQLite WAL + FTS5 Audit Journal:**
  - Every attempted, denied, approved, aborted, and executed action is indexed for instant full-text search.

---

## Build & Run

```powershell
# Headless daemon (no system tray)
cargo run --release -- run --headless

# With native system tray badges (Idle=Slate, Acting=Cyan, Approval=Amber, Halted=Crimson)
cargo run --release --features tray -- run

# Quick CLI inspection (uses mock backend on Linux/macOS, native UIA3 on Windows)
cargo run -- windows
cargo run -- tree
cargo run -- act open_app --app notepad --dry-run
```

## Connect to Any MCP Client (`mcp.json`)

```json
{
  "mcpServers": {
    "voxtray": {
      "command": "voxtray",
      "args": ["mcp"]
    },
    "frametray": {
      "command": "frametray",
      "args": ["mcp"]
    },
    "desktray": {
      "command": "desktray",
      "args": ["mcp", "--bridge"]
    }
  }
}
```

## Chrome Raw CDP Setup

Launch Chrome with remote debugging enabled on your chosen profile (no Playwright or Node required):

```powershell
chrome.exe --remote-debugging-port=9222 --user-data-dir="%LOCALAPPDATA%\desktray\chrome-profile"
```

> **Port `9222` tip:** If your already-running Chrome owns `127.0.0.1:9222` (returning `404` on `/json/list`), launch a dedicated CDP Chrome profile on a separate port (e.g. `9229`) and set `port = 9229` under `[cdp]` in `config.toml` (or set `DESKTRAY_CDP_PORT=9229`).

Then call `desktray_browser_tabs` and `desktray_browser_snapshot` over MCP or `GET http://127.0.0.1:4831/api/v1/browser/tree`.

## Prebuilt Releases & Versioning

Prebuilt binaries for **`win-x64`**, **`linux-x64`**, **`osx-arm64`**, and **`osx-x64`** (with `SHA256SUMS.txt`) are published automatically on every `v*` tag via [.github/workflows/release.yml](.github/workflows/release.yml):

1. Bump `version` in `Cargo.toml` and run `cargo check` so `Cargo.lock` updates.
2. Move entries from `[Unreleased]` to `[X.Y.Z] - YYYY-MM-DD` in [CHANGELOG.md](CHANGELOG.md).
3. Commit, tag, and push:

```bash
git commit -am "chore(release): vX.Y.Z"
git tag -a vX.Y.Z -m "DeskTray vX.Y.Z"
git push origin main vX.Y.Z
```

CI verifies the tag matches `Cargo.toml`, runs tests + `clippy`, builds all 4 release archives with `--locked --features tray`, generates `SHA256SUMS.txt`, and publishes the GitHub Release using the matching `CHANGELOG.md` section.

## License

MIT — see [LICENSE](LICENSE).
