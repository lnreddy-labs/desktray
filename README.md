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

### High-Performance Execution Runtime Highlights

- **Intelligent Multi-Action Execution Engine (`desktray_execute_plan`):**
  - Execute complex multi-step desktop & browser workflows locally in **one MCP invocation** with DAG `depends_on`, conditionals, `{{var}}` interpolation, local pre/postconditions, safe idempotent retries, timeouts, and per-execution cancellation — **zero intermediate LLM calls**.
- **High-Performance Cached Windows UIA3 & Persistent Refs:**
  - Dedicated persistent MTA COM worker thread with `IUIAutomationCacheRequest` batched property & control-pattern caching (`Name`, `AutomationId`, `ControlType`, `ClassName`, `BoundingRectangle`, `IsEnabled`, `IsOffscreen`, `RuntimeId`, and supported patterns).
  - Semantic pattern-first actuation (`InvokePattern`, `ValuePattern`, `TextPattern`, `TogglePattern`, `ExpandCollapsePattern`, `SelectionItemPattern`, `ScrollPattern`, `WindowPattern`) with out-of-process `SetWinEventHook` cache invalidation and automatic stale-ref reacquisition.
- **Adaptive 3-Tier Execution Strategy:**
  - **Tier 1 (Native/Semantic):** UIA3 control patterns, Win32 APIs, and **pooled raw Chrome CDP** WebSocket sessions (zero Playwright/Node bloat).
  - **Tier 2 (Direct Input):** Focus-aware `SendInput` keyboard shortcuts, cached element bounds, and automatic CDP-to-UIA/keyboard fallback when CDP is unavailable.
  - **Tier 3 (Visual Fallback):** Triggered only when controls expose no UIA patterns/bounds or lower tiers fail, surfacing structured diagnostics so the upstream orchestrator can query FrameTray independently.
- **Local Verification & Zero Unnecessary Screenshots:**
  - Verifies 14 local postcondition types (`window_exists`, `document_contains`, `browser_url_contains`, `browser_tab_count`, `file_exists`, `element_state`, etc.) without LLM calls.
  - Explicit `VisualPolicy` (`never`, `on_failure` *(default)*, `checkpoints`, `every_action`) eliminates redundant per-action screenshots while maintaining strict daemon separation from **FrameTray**.
- **Hard Local Safety Envelope:**
  - `observe` (read-only — permits `read_content` & `verify`, blocks mutations), `confirm` *(default — pre-validates entire multi-step plans before Step 1 so batches can never bypass approval)*, `execute` (still enforces hard-blocked executables & blocked URL schemes).
  - Foreground-drift guard & global **`Ctrl+Shift+F12` kill switch** immediately cancel active plans/actions and halt further mutations until reset.
- **Dual-Transport Native MCP (22 Tools, 5 Resources, 3 Prompts):**
  - Streamable HTTP (`POST/GET/DELETE http://127.0.0.1:4831/mcp`), stdio standalone (`desktray mcp`), and stdio bridge (`desktray mcp --bridge`).
- **SQLite WAL + FTS5 Audit Journal:**
  - Every attempted, denied, approved, aborted, and executed action or plan is indexed for instant full-text search.

### Documentation

- [Architecture Audit (`docs/ARCHITECTURE_AUDIT.md`)](docs/ARCHITECTURE_AUDIT.md)
- [Runtime Architecture (`docs/ARCHITECTURE.md`)](docs/ARCHITECTURE.md)
- [MCP Tools, Plan Examples & Troubleshooting (`docs/MCP_GUIDE.md`)](docs/MCP_GUIDE.md)
- [14-Scenario Performance Benchmarks (`docs/BENCHMARKS.md`)](docs/BENCHMARKS.md)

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
