# DeskTray Architecture Audit (Stage 1)

**Baseline Version:** `desktray v0.1.1` (commit `de9b0a5`)  
**Audit Date:** 2027-01-01  
**Target:** Evolve DeskTray into a high-performance, generic Windows desktop execution runtime with minimal AI inference, minimal latency, and maximum reliability while preserving strict independence from FrameTray.

---

## 1. Current Architecture & Module Inventory

DeskTray is a clean, pure-Rust local automation daemon (`~3,800 LOC` across 14 source files) built on Tokio, Axum, `windows-rs` (`0.58`), `tokio-tungstenite`, and SQLite (`rusqlite` with WAL + FTS5).

| Module | Responsibility | Key Types & Entrypoints |
| :--- | :--- | :--- |
| `src/main.rs` | CLI (`clap`), Tokio runtime bootstrap, optional system tray, Windows global hotkey listener | `Commands::{Run, Mcp, Status, Windows, Tree, Act, Abort, Reset, Config}` |
| `src/config.rs` | TOML + `DESKTRAY_*` env config loader | `AppConfig`, `BackendConfig`, `PolicyConfig`, `CdpConfig`, `FrameTrayConfig`, `StorageConfig` |
| `src/models.rs` | Core DTOs and domain enums | `WindowInfo`, `AxNode`, `AxSnapshot`, `ActionKind` (17 variants), `ActionRequest`, `ActionResult`, `VerificationInfo`, `ApprovalRecord`, `AuditRecord`, `DaemonEvent` |
| `src/engine.rs` | Central orchestration engine, single-action execution, global `@e`/`@w` ref maps, kill switch, approvals, audit | `DeskTrayEngine`, `EngineInner`, `execute()`, `snapshot_desktop()`, `snapshot_browser()` |
| `src/platform/mod.rs` | Platform-agnostic backend trait + SHA-256 tree hashing | `DesktopBackend`, `compute_tree_hash()`, `create_backend()` |
| `src/platform/windows.rs` | Native Windows UIA3 (`IUIAutomation`), Win32 `EnumWindows`, `SendInput`, `ShellExecuteW`, `RegisterHotKey` | `WindowsBackend`, `capture_ax_tree_sync()`, `walk_uia()`, `act_on_node_sync()`, `spawn_kill_switch_listener()` |
| `src/platform/mock.rs` | Deterministic in-memory desktop backend for Linux/macOS/CI | `MockBackend` (Outlook, Chrome, dynamically opened empty windows) |
| `src/cdp.rs` | Zero-Playwright raw Chrome DevTools Protocol client (HTTP `/json/*` + WebSocket commands) | `CdpClient`, `CdpSession`, `list_tabs()`, `capture_ax_tree()`, `click_node_kind()`, `type_into_node()` |
| `src/frametray.rs` | Optional HTTP client to FrameTray (`127.0.0.1:4830/api/v1/capture` & `/health`) | `FrameTrayClient`, `capture_verification_frame()` |
| `src/policy.rs` | Hard local safety policy (`observe` / `confirm` / `execute`), blocklists, risky labels, URL scheme guards | `PolicyEngine`, `PolicyDecision::{Allow, RequireApproval, Deny}` |
| `src/storage.rs` | SQLite WAL + FTS5 persistence for audits, approvals, webhooks & deliveries | `Storage` |
| `src/events.rs` | In-process `tokio::sync::broadcast` event bus | `EventBus` |
| `src/api/mod.rs` | Axum REST (`/api/v1/*`), SSE, WebSocket, HMAC-SHA256 webhook dispatcher, Bearer auth middleware | `build_router()`, `spawn_webhook_dispatcher()` |
| `src/mcp.rs` | Native JSON-RPC 2.0 MCP server (Streamable HTTP `/mcp`, stdio standalone, stdio bridge) | `McpState`, 14 tools, 4 resources, 2 prompts |
| `src/tray.rs` | Optional native system tray (`--features tray`) with 32x32 RGBA state badges | `run_tray_loop()` |

---

## 2. Capabilities Worth Retaining

1. **Pure-Rust, zero-Node/Playwright daemon architecture** — fast startup, low memory footprint, single static binary.
2. **Compact `@eN` / `@wN` accessibility action graph (`AxSnapshot::to_compact_text`)** — dramatically more token-efficient than raw DOM HTML or full-screen screenshots.
3. **Hard local safety envelope (`PolicyEngine`)** — `observe`/`confirm`/`execute` modes, hard-blocked apps (`regedit`, `diskpart`, `format`, `bcdedit`), dangerous URL scheme blocking (`javascript:`, `file:`, `vbscript:`), risky-label confirmation gating, and `Ctrl+Shift+F12` global kill switch with `CancellationToken`.
4. **SQLite WAL + FTS5 audit log & approval persistence (`Storage`)** — reliable local accountability and full-text search.
5. **Dual-transport native MCP (`Streamable HTTP` + `stdio` + `stdio --bridge`)** and REST/SSE/WS/Webhook APIs.
6. **Raw CDP WebSocket actuation with JS fallback (`src/cdp.rs`)** — avoids Playwright overhead while handling shadow/unboxed elements cleanly.
7. **Deterministic `MockBackend`** — enables full headless CI and repeatable testing on Linux/macOS without a Windows desktop.
8. **Clean daemon separation from FrameTray** — communicates only over optional HTTP and degrades gracefully when FrameTray is offline.

---

## 3. End-to-End Execution Lifecycle & Latency Breakdown

Tracing a typical 5-step workflow (e.g., *Open Notepad -> Read active document -> Create new tab -> Write "Hello Jarvis" -> Verify content*) in `v0.1.1`:

```text
User -> Agent (LLM #1) -> MCP desktray_open_app
          -> DeskTray: pre-AX-tree + pre-FrameTray-capture + ShellExecuteW + sleep(120ms) + post-AX-tree + post-FrameTray-capture
       -> Agent (LLM #2) -> MCP desktray_snapshot_window (full UIA walk)
       -> Agent (LLM #3) -> MCP desktray_act(press_keys "ctrl+t")
          -> DeskTray: pre-AX-tree + pre-FrameTray-capture + SendInput + sleep(120ms) + post-AX-tree + post-FrameTray-capture
       -> Agent (LLM #4) -> MCP desktray_snapshot_window (full UIA walk)
       -> Agent (LLM #5) -> MCP desktray_act(type_text "Hello Jarvis")
          -> DeskTray: pre-AX-tree + pre-FrameTray-capture + SendInput + sleep(120ms) + post-AX-tree + post-FrameTray-capture
       -> Agent (LLM #6) -> MCP desktray_snapshot_window (full UIA walk to verify)
```

For just 3 mutating actions + 2 reads, `v0.1.1` incurs:
- **6 LLM inference round trips** (seconds to tens of seconds of wall-clock latency)
- **6 separate MCP tool calls**
- **9 full UIA3 tree walks** (each doing thousands of uncached cross-process COM calls)
- **6 FrameTray screenshot HTTP calls** (`pre` + `post` on every action by default!)
- **360ms of hardcoded `verify_delay_ms` sleeps**
- **Zero semantic postcondition checks** (only coarse SHA-256 hash diffing)

---

## 4. Performance Bottlenecks & Architectural Gaps (with Source References)

### B1. Single-Action Execution Model & MCP Fragmentation (`P0`)
- **Locations:** `src/engine.rs:233` (`DeskTrayEngine::execute`), `src/mcp.rs:461-605` (`tool_definitions`).
- **Issue:** Every action requires a separate MCP call and LLM decision turn. There is no structured multi-step execution plan, no step dependency graph, no conditional branching, no cross-step variable/context binding, and no batched local execution report.

### B2. Uncached Per-Property Cross-Process UIA3 Traversal & Repeated COM Init (`P0`)
- **Locations:** `src/platform/windows.rs:333-349` (`ComGuard`), `351-395` (`capture_ax_tree_sync`), `397-468` (`walk_uia`).
- **Issues:**
  - Every snapshot calls `CoInitializeEx(COINIT_MULTITHREADED)` + `CoCreateInstance(&CUIAutomation)` + `CoUninitialize()` on a fresh `spawn_blocking` thread instead of reusing a dedicated MTA UIA worker thread.
  - `walk_uia()` invokes `GetFirstChildElement` / `GetNextSiblingElement` without `IUIAutomationCacheRequest`, making **8–10 separate cross-process COM calls per visited node** (`CurrentControlType`, `CurrentName`, `CurrentAutomationId`, `GetCurrentPropertyValue`, `CurrentBoundingRectangle`, `CurrentIsEnabled`, `CurrentHasKeyboardFocus`).
  - Does not fetch `ClassName`, `IsOffscreen`, `RuntimeId`, `ProcessId`, or supported Control Pattern availability flags.
  - Sets `backend_id: None` (`src/platform/windows.rs:453`), discarding the UIA RuntimeId needed for direct element reacquisition.
  - **Resource leak found:** `enum_window_cb()` (`src/platform/windows.rs:303-309`) calls `OpenProcess(...)` without calling `CloseHandle(proc_h)`, leaking a kernel process handle for every visible window on every `list_windows()` call.

### B3. Coordinate-First Actuation Instead of Semantic Pattern Priority (`P0`)
- **Locations:** `src/platform/windows.rs:512-571` (`act_on_node_sync`).
- **Issues:**
  - For `Click` and `Invoke`, lines `520-523` immediately call `send_mouse_click(cx, cy, action)` whenever `node.bounds` is present — bypassing `InvokePattern` and physically hijacking the cursor!
  - Even if `bounds` were missing for `Invoke`, line `529` resolves `GetForegroundWindow()` (the top-level window) instead of the target control.
  - `SetValue` (lines `538-558`) clicks coordinates first, re-creates `CUIAutomation`, and only then queries `ValuePattern` on `GetFocusedElement()`.
  - Missing semantic patterns: `TextPattern`, `TogglePattern`, `ExpandCollapsePattern`, `SelectionPattern`, `SelectionItemPattern`, `ScrollPattern`, `WindowPattern`.
  - `send_key_chord()` (`src/platform/windows.rs:655-676`) lacks arrow keys, `Home`/`End`/`PageUp`/`PageDown`, `Delete`/`Insert`, and `F1`–`F11`.

### B4. Volatile Global `@e`/`@w` Ref Maps Without Sessions, Staleness Detection, or Reacquisition (`P0`)
- **Locations:** `src/engine.rs:24-33` (`EngineInner`), `199-206`, `222-229`, `257-284`.
- **Issues:**
  - `desktop_refs` and `browser_refs` are single flat global maps overwritten wholesale by every snapshot — inspecting window B destroys all references for window A.
  - No `session_id` isolation, no TTL or staleness metadata, no process/window identity (`pid`, `hwnd`, `process_name`) verified on reuse, and no deterministic element reacquisition (`RuntimeId` -> `AutomationId` -> `role + name`) when a reference becomes stale.
  - No UIA event-driven cache invalidation (`StructureChanged`, `PropertyChanged`, `FocusChanged`, `WindowOpened`/`WindowClosed`).

### B5. Double Full-Tree Capture + Double FrameTray Screenshot on Every Single Action (`P0`)
- **Locations:** `src/engine.rs:384-411` (pre-action capture), `462-505` (sleep + post-action capture); `src/config.rs:146-155` (`verify_after_action: true` default).
- **Issues:**
  - Every action with `skip_verify: false` runs **2 full AX tree walks + 2 FrameTray HTTP screenshot requests + 120ms sleep**.
  - When FrameTray is offline, every action pays connection-failure overhead (up to `800ms` timeout if filtered) twice.
  - There is no visual inspection policy (`Never` / `OnFailure` / `Checkpoints` / `EveryAction`) and no visual state reuse/deduplication.
  - Post-action verification only reports `tree_changed: Option<bool>` rather than semantic postconditions (window opened, document contains text, URL matches, file saved, control value equals expected).

### B6. Repeated CDP Tab Discovery & Per-Call WebSocket Teardown (`P1`)
- **Locations:** `src/cdp.rs:237-532`.
- **Issues:**
  - Every CDP operation calls `resolve_tab()` (`GET /json/list`), opens a brand-new WebSocket (`CdpSession::connect`), calls `DOM.enable`, executes 1–3 commands, and closes the WebSocket (`session.close()`).
  - Missing CDP capabilities needed for multi-step browser workflows: tab close (`Target.closeTarget` / `/json/close`), tab activate (`/json/activate`), close-other-tabs, fast page URL/title/content read (`Runtime.evaluate`) without full AX tree dump, and bookmark operations / keyboard fallback when CDP is unavailable.

### B7. Coarse Snapshot Granularity & Redundant MCP Payloads (`P1`)
- **Locations:** `src/platform/mod.rs:39-44`, `src/mcp.rs:611-622`, `690-701`.
- **Issues:**
  - Only full-window snapshots exist — no targeted subtree snapshot, no focused-control snapshot, no element-detail lookup, no incremental diff/refresh, and no direct content reader.
  - `desktray_snapshot_window` and `desktray_browser_snapshot` return **both** `compact` text and the full `nodes` JSON array unconditionally, inflating token usage.

### B8. Missing Adaptive Tiered Execution & Telemetry (`P0`)
- **Locations:** `src/engine.rs:603-709` (`perform_action`).
- **Issues:**
  - No unified 3-tier execution selector (Tier 1 Native/Semantic -> Tier 2 Direct Keyboard/Mouse -> Tier 3 Visual Fallback).
  - No recording of which strategy was chosen, why, or what fallbacks were attempted.
  - No application capability discovery tool/API (ownership, available automation mechanisms, supported patterns).

### B9. Missing Batch Safety Pre-Validation & Foreground Guard (`P0`)
- **Locations:** `src/policy.rs:40-159`, `src/engine.rs:233-375`.
- **Issues:**
  - `PolicyEngine` only evaluates one `ActionRequest` at a time and marks all `ActionKind`s as `is_mutating() == true` (`src/models.rs:252-254`).
  - No plan-level pre-validation to ensure a batch cannot smuggle blocked/risky steps past approval, no target-application/foreground-drift verification before raw input, and no per-execution cancellation handle distinct from the global kill switch.

---

## 5. Proposed Architectural Improvements & Expected Impact

| Improvement | Target Module(s) | Expected Impact |
| :--- | :--- | :--- |
| **Multi-Action Execution Engine** (DAG deps, conditionals, variables, pre/postconditions, timeouts, cancel, trace) | `src/plan.rs`, `src/engine.rs` | 5–10x reduction in LLM round trips & MCP calls (routine workflows -> 1 plan call) |
| **UIA3 `IUIAutomationCacheRequest` + persistent MTA worker thread + RuntimeId + Handle leak fix** | `src/platform/windows.rs`, `src/platform/mod.rs` | 5–10x faster UIA tree snapshots (single cached IPC per node vs 8–10 calls); zero handle leaks |
| **Session-Scoped Persistent Ref Registry + Smart Reacquisition + Event-Driven Invalidation** | `src/session.rs`, `src/platform/windows.rs` | Eliminates redundant full-tree walks across steps; safe multi-window/multi-session ref reuse |
| **Adaptive 3-Tier Strategy Orchestrator** (Semantic Patterns -> Direct Input -> Visual Fallback) | `src/strategy.rs`, `src/platform/windows.rs`, `src/cdp.rs` | Semantic UIA3 patterns work without moving cursor or stealing focus; graceful fallback chain |
| **Local Postcondition Verification & Deterministic Recovery** | `src/verify.rs`, `src/plan.rs` | Zero LLM calls for verification; safe idempotent retries; structured `execution_ok` vs `verification_ok` |
| **Visual Inspection Policy (`OnFailure` / `Checkpoints` / `Never` / `EveryAction`)** | `src/config.rs`, `src/frametray.rs`, `src/engine.rs` | Eliminates 100% of unnecessary per-action screenshots; strict FrameTray independence preserved |
| **Pooled CDP WebSocket Sessions + Tab Management + UIA/Keyboard Fallback** | `src/cdp.rs`, `src/strategy.rs` | Eliminates per-action WS handshake & `/json/list` overhead; full tab/bookmark/content workflows |
| **8 Composable MCP Tools + REST Parity** | `src/mcp.rs`, `src/api/mod.rs` | Concise, high-leverage agent interface while maintaining 100% backward compatibility with all 14 v0.1 tools |

---

## 6. Implementation Risks & Backward-Compatibility Strategy

1. **Windows COM/UIA3 Threading (`COINIT_MULTITHREADED`):**
   - *Risk:* Sharing COM interface pointers across threads or mixing STA/MTA causes `RPC_E_CHANGED_MODE` or deadlocks.
   - *Mitigation:* Isolate all `IUIAutomation` COM objects and UIA event handlers on a dedicated MTA worker thread communicating via typed request/response channels; verify compilation continuously with `cargo check --target x86_64-pc-windows-gnu`.
2. **Backward Compatibility of Existing MCP/REST/Config/Tests:**
   - *Risk:* Existing callers (`desktray_act`, `desktray_snapshot_window`, `POST /api/v1/act`, existing `config.toml` files, and the 11 existing tests) could break if DTOs or defaults change incompatibly.
   - *Mitigation:* Keep all 14 existing MCP tools, all REST endpoints, and all `ActionKind` variants intact; add new fields with `#[serde(default)]` and `#[serde(skip_serializing_if = ...)]`; honor explicit `frametray.verify_after_action = true` when set in single-action mode while defaulting plans to `VisualPolicy::OnFailure` (zero unnecessary screenshots).
3. **Strict FrameTray Separation:**
   - *Risk:* Accidentally duplicating FrameTray screen capture/recording inside DeskTray or introducing a hard dependency.
   - *Mitigation:* DeskTray never captures screen video/recordings or imports FrameTray internals. FrameTray remains a strictly optional HTTP peer; when unreachable, DeskTray operates at 100% capability and reports `visual_fallback_recommended` when visual evidence would help the orchestrator.
4. **Safety Envelope Integrity Under Batch Execution:**
   - *Risk:* A multi-step plan could execute risky actions or hit an unintended window after focus shifts.
   - *Mitigation:* Pre-validate every step through `PolicyEngine` before executing step 1; pause the entire plan if any step requires approval; enforce foreground/application guards and kill-switch checks before every step.
