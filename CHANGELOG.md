# Changelog

All notable changes to **DeskTray** are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2027-01-01

### Added
- **Intelligent Multi-Action Execution Engine (`src/plan.rs`, `desktray_execute_plan`, `POST /api/v1/plans/execute`):** Execute multi-step desktop & browser plans locally in a single invocation with DAG `depends_on`, conditionals, `{{var}}` interpolation, local preconditions/postconditions, safe retries, timeouts, per-execution cancellation, foreground drift guard, and structured diagnostic traces.
- **High-Performance Windows UIA3 (`src/platform/windows.rs`):** Dedicated persistent MTA COM worker thread, `IUIAutomationCacheRequest` batched property & control-pattern caching (`Name`, `AutomationId`, `ControlType`, `ClassName`, `BoundingRectangle`, `IsEnabled`, `IsOffscreen`, `RuntimeId`, pattern availability), semantic pattern-first actuation (`Invoke`, `Value`, `Text`, `Toggle`, `ExpandCollapse`, `SelectionItem`, `Scroll`, `Window`), targeted snapshot modes (`full`, `subtree`, `focused`, `element`, `incremental`), and out-of-process `SetWinEventHook` cache invalidation.
- **Session-Scoped Persistent `@e`/`@w` Reference Registry (`src/session.rs`):** Isolates references per session and per window/tab, detects stale refs, and automatically reacquires controls (`RuntimeId -> AutomationId -> Role+Name`) without full-tree dumps.
- **Adaptive 3-Tier Execution Strategy (`src/strategy.rs`):** Dynamically routes between Tier 1 (UIA3/Win32/CDP), Tier 2 (direct keyboard/mouse shortcuts & CDP-to-UIA fallback), and Tier 3 (visual fallback recommendation), recording strategy telemetry per step.
- **Local Postcondition Verification & Recovery (`src/verify.rs`):** 14 zero-LLM local postcondition predicates (`window_exists`, `window_closed`, `window_focused`, `control_exists`, `control_value_equals/contains`, `document_contains/equals`, `browser_url_contains/equals`, `browser_tab_count`, `file_exists`, `element_state`, `tree_changed`) plus deterministic `RecoveryCheckpoint` support.
- **Pooled Raw Chrome CDP (`src/cdp.rs`):** Persistent per-tab WebSocket session pool, short-TTL tab cache, tab close/activate/close-other-tabs, and fast `get_page_info`/`read_page_content` without full AX tree dumps.
- **8 New Composable MCP Tools & REST Parity (`src/mcp.rs`, `src/api/mod.rs`):** `desktray_execute_plan`, `desktray_inspect`, `desktray_read_content`, `desktray_query_ui`, `desktray_refresh_context`, `desktray_verify`, `desktray_cancel_execution`, `desktray_diagnostics` (preserving all 14 v0.1 tools).
- **Explicit Visual Inspection Policy (`VisualPolicy`):** `never`, `on_failure` (default — zero unnecessary screenshots), `checkpoints`, and `every_action`, preserving strict daemon separation from FrameTray.
- **Automated 14-Scenario Benchmark Suite (`tests/benchmarks.rs`)** and comprehensive architecture/MCP documentation (`docs/ARCHITECTURE_AUDIT.md`, `docs/ARCHITECTURE.md`, `docs/MCP_GUIDE.md`, `docs/BENCHMARKS.md`).

### Fixed
- **Win32 Handle Leak in `enum_window_cb` (`src/platform/windows.rs`):** Properly calls `CloseHandle` after `OpenProcess` when querying window process names.
- **Expanded Win32 Virtual Key Chord Table (`src/platform/windows.rs`):** Added `F1`–`F11`, arrow keys, `Home`, `End`, `PageUp`, `PageDown`, `Delete`, and `Insert`.

## [0.1.1] - 2026-12-31

### Fixed
- **CDP `@w` actions routed directly to Chrome CDP with JS fallback:** Actions targeting `@wN` (`click`, `double_click`, `right_click`, `invoke`, `focus`, `type_text`, `set_value`) now route directly to `CdpClient` instead of falling through to the desktop UIA3 backend (`node '@w5' has no bounding rectangle`). Each CDP call uses a single persistent WebSocket session (`DOM.enable` → `DOM.scrollIntoViewIfNeeded` → `DOM.getBoxModel` → `Input.dispatchMouseEvent`) with automatic `DOM.resolveNode` + `Runtime.callFunctionOn` JS click/input fallback, and `verify-after-act` now diffs the browser AX tree for `@w` actions.
- **FrameTray `verify-after-act` integration:** Removed invalid boolean `"save_to_session": false` from `POST /api/v1/capture` (FrameTray expects `Option<Uuid>`), increased capture timeout to `5000ms`, and added warning logs on non-2xx or JSON decode errors so `verification.frametray_reachable` and `pre_frame_id`/`post_frame_id`/`visual_changed` populate correctly.
- **Windows global kill-switch hotkey registration:** Changed default hotkey from bare `F12` (reserved by Windows for the debugger in `RegisterHotKey`) to `Ctrl+Shift+F12`, implemented full modifier + key chord parsing (`Ctrl`/`Shift`/`Alt`/`Win` + `F1`–`F12`, letters, `Esc`, `Pause`, `Space`) with `MOD_NOREPEAT`, and logged the underlying OS error on failure.

### Changed
- Documented running a dedicated Chrome CDP profile on a separate port (e.g. `9229`) when regular Chrome already owns `127.0.0.1:9222` (returning `404` on `/json/list`).

## [0.1.0] - 2026-12-31

### Added
- Pure-Rust local actuation daemon listening on `127.0.0.1:4831` — the **Hands** companion to **VoxTray** (`:4829`) and **FrameTray** (`:4830`).
- Native Windows UI Automation 3 (`IUIAutomation`) backend (`windows-rs`) compressing windows into compact `@e1..@eN` ref-indexed action graphs, with `Invoke`/`Value` patterns, `SendInput`, `ShellExecuteW`, and a global `F12` kill-switch hotkey.
- Deterministic cross-platform `mock` backend for development and CI on Linux/macOS.
- Zero-Playwright raw Chrome DevTools Protocol (`CDP`) WebSocket client (`tokio-tungstenite`) extracting `Accessibility.getFullAXTree` as `@w1..@wN` refs.
- Optional **FrameTray** visual verification client (`POST /api/v1/capture` on `:4830`) comparing pre/post action UIA SHA-256 hashes and perceptual `dhash` values (gracefully degrades if offline).
- Hard local safety policy engine (`observe` / `confirm` / `execute`), risky-label approval gating (`send`, `delete`, `pay`, `submit`, etc.), hard-blocked executables, URL scheme guards, and instant `CancellationToken` kill switch.
- SQLite (WAL + FTS5) persistence for full-text searchable action audits, approval queue, and HMAC-SHA256 webhooks.
- Dual-transport native JSON-RPC 2.0 MCP server (`POST/GET/DELETE /mcp` Streamable HTTP and `desktray mcp [--bridge]` stdio) exposing **14 tools**, **4 resources**, and **2 prompts**.
- REST (`/api/v1/*`), SSE (`/api/v1/stream/sse`), and WebSocket (`/api/v1/stream/ws`) APIs with optional bearer auth.
- Optional native system tray (`--features tray`) with programmatic 32×32 RGBA status badges (Slate = Idle, Cyan = Acting, Amber = Approval, Crimson = Halted).
- Responsive GitHub Pages showcase site ([lnreddy-labs.github.io/desktray](https://lnreddy-labs.github.io/desktray/)) with interactive action-graph preview, safety simulator, and quickstart snippets.
- Unified CI & Release GitHub Actions workflow building `win-x64`, `linux-x64`, `osx-arm64`, and `osx-x64` binaries with `SHA256SUMS.txt` and SemVer tag verification.
