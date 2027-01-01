# DeskTray Architecture — High-Performance Windows Desktop Execution Runtime

## Core Philosophy

> **AI understands and decides what needs to happen. DeskTray knows how to execute it efficiently.**

DeskTray is a pure-Rust, 100% local Windows desktop execution engine designed to eliminate repeated `screenshot -> LLM -> single click -> screenshot -> LLM` loops. An upstream AI client (Jarvis, Copilot SDK, Claude Desktop, Cursor, or any MCP client) generates a structured multi-action plan once; DeskTray executes it locally via native Windows UIA3 semantic patterns, Win32 APIs, and pooled raw Chrome CDP, verifies postconditions locally, recovers deterministically from transient issues, and returns a concise execution report.

---

## System Boundaries & Strict FrameTray Separation

DeskTray and FrameTray are completely independent binaries, daemons, codebases, and MCP servers:

| Daemon | Port | Exclusive Responsibilities |
| :--- | :--- | :--- |
| **DeskTray** | `127.0.0.1:4831` | Windows UIA3, Win32 window/process control, keyboard/mouse input, raw Chrome CDP, batch execution engine, session-scoped `@e`/`@w` ref caching, semantic inspection, local postcondition verification, safety/approval gating, kill switch, execution diagnostics. |
| **FrameTray** | `127.0.0.1:4830` | Screen capture, screen recording, scene detection, dHash deduplication, visual evidence, contact sheets, live visual streams. |

**Mandatory Separation Rules:**
- DeskTray operates at **100% capability** when FrameTray is stopped, disabled, or uninstalled.
- DeskTray never duplicates FrameTray's recording/capture pipelines and imports zero FrameTray internal modules.
- Optional visual inspection is governed by an explicit `VisualPolicy` (`never`, `on_failure`, `checkpoints`, `every_action`), defaulting to `on_failure` (zero screenshots during routine deterministic workflows).
- When a custom-rendered or ambiguous control requires visual reasoning, DeskTray returns `needs_agent_reasoning: true` with `tier: "visual_fallback"` so the upstream orchestrator can query FrameTray via FrameTray's own MCP server.

---

## Module Architecture

```text
src/
├── main.rs            # CLI (run, mcp [--bridge], status, windows, tree, act, abort, reset, config)
├── config.rs          # AppConfig ([server], [backend], [execution], [policy], [cdp], [frametray], [storage])
├── models.rs          # Backward-compatible DTOs (AxNode, AxSnapshot, ActionKind, StrategyRecord, VisualPolicy, ...)
├── engine.rs          # DeskTrayEngine: orchestrates plans, single actions, sessions, approvals, diagnostics
├── plan.rs            # ExecutionPlan schema, DAG validation, {{var}} interpolation, PlanExecutionReport
├── session.rs         # SessionManager: isolated sessions, persistent @e/@w refs, TTL + event invalidation, visual cache
├── strategy.rs        # Adaptive 3-tier execution engine (Tier 1 Native/Semantic -> Tier 2 Direct Input -> Tier 3 Visual)
├── verify.rs          # Local postcondition verifier (14 predicates) & deterministic RecoveryCheckpoints
├── policy.rs          # Hard local safety envelope (Observe/Confirm/Execute, risk classification, batch pre-validation)
├── cdp.rs             # Pooled raw Chrome CDP WebSocket client, cached tab list, tab lifecycle & content readers
├── frametray.rs       # Strictly optional HTTP peer client honoring VisualPolicy
├── storage.rs         # SQLite WAL + FTS5 audit journal, approvals, HMAC webhooks
├── events.rs          # Broadcast EventBus (SSE, WebSocket, webhooks, MCP SSE, system tray)
├── api/mod.rs         # Axum REST (/api/v1/*), SSE, WebSocket, Bearer auth, HMAC webhook dispatcher
├── mcp.rs             # Native JSON-RPC 2.0 MCP server (22 tools, 5 resources, 3 prompts)
├── tray.rs            # Optional native system tray icon (--features tray)
└── platform/
    ├── mod.rs         # DesktopBackend async trait + capability discovery + SHA-256 tree hash
    ├── windows.rs     # Persistent MTA UIA3 worker, IUIAutomationCacheRequest, semantic patterns, WinEvent hook
    └── mock.rs        # Rich deterministic cross-platform mock backend (Outlook, Chrome, Notepad, Explorer, Canvas)
```

---

## Key Subsystems

### 1. Multi-Action Execution Engine (`src/plan.rs`, `src/engine.rs`)
- Executes multi-step workflows in a single MCP/REST call (`desktray_execute_plan` / `POST /api/v1/plans/execute`).
- Supports DAG `depends_on`, conditional execution (`IfStepSucceeded`, `IfStepFailed`, `IfVarEquals`, `IfVarContains`, `IfVarTruthy`, `IfCheck`), step preconditions/postconditions, `save_output_as` + `{{var}}` interpolation, per-step and plan-level timeouts, per-execution cancellation (`desktray_cancel_execution`), and structured traces (`desktray_diagnostics`).
- **Batch Safety Pre-Validation:** Every step in a plan is evaluated by `PolicyEngine` *before* Step 1 executes. A batch containing a blocked executable (`regedit`) is denied atomically; a batch containing an unapproved risky step (`Send`, `close_window`, `browser_close_other_tabs`) pauses cleanly in `waiting_approval` without mutating the desktop.

### 2. High-Performance Windows UIA3 (`src/platform/windows.rs`)
- **Persistent MTA Worker Thread:** Initializes COM (`COINIT_MULTITHREADED`), `IUIAutomation`, `ControlViewWalker`, and `IUIAutomationCacheRequest` **once** per daemon lifetime instead of per call.
- **Batched Property & Pattern Caching:** Fetches `Name`, `AutomationId`, `ControlType`, `ClassName`, `BoundingRectangle`, `IsEnabled`, `IsOffscreen`, `HasKeyboardFocus`, `ProcessId`, `RuntimeId`, `Value`, and pattern availability flags in a single cross-process IPC per node via `GetFirstChildElementBuildCache` / `GetNextSiblingElementBuildCache`.
- **Semantic Pattern Priority:** Locates live controls via `AutomationId` / `Name` / `RuntimeId` and invokes native patterns (`InvokePattern`, `ValuePattern`, `TextPattern`, `TogglePattern`, `ExpandCollapsePattern`, `SelectionItemPattern`, `ScrollPattern`, `WindowPattern`) before touching physical mouse coordinates.
- **Event-Driven Invalidation:** Out-of-process `SetWinEventHook` listener streams `FocusChanged`, `WindowOpened`, `WindowClosed`, `StructureChanged`, and `PropertyChanged` events to `SessionManager` to invalidate stale caches without polling.
- **Targeted Snapshots:** Supports `full`, `subtree`, `focused` (single `GetFocusedElementBuildCache` call), `element` (`FindFirstBuildCache`), and `incremental` modes.

### 3. Persistent Session References (`src/session.rs`)
- Isolates `@eN` and `@wN` refs per `session_id` and per `window_id` / `tab_id` (inspecting Window B never wipes Window A's refs, and explicit `window_id` lookups never leak across windows).
- Tracks `pid`, `process_name`, `runtime_id`, `automation_id`, and TTL.
- Automatically reacquires stale elements (`RuntimeId -> AutomationId -> Role+Name`) without forcing a new LLM turn, and cleanly errors if the owning window closed.

### 4. Adaptive 3-Tier Execution Strategy (`src/strategy.rs`)
- **Tier 1 (`NativeSemantic`):** UIA3 patterns, Win32 APIs, pooled Chrome CDP.
- **Tier 2 (`DirectInput`):** Keyboard shortcuts (`Ctrl+T`, `Ctrl+L`, `Ctrl+W`, `Ctrl+D`, `Ctrl+S`), focus-aware unicode `SendInput`, cached element bounds, and automatic CDP-to-UIA/keyboard fallback when Chrome CDP is unavailable.
- **Tier 3 (`VisualFallback`):** Activated only when controls expose no UIA patterns/bounds or lower tiers fail; sets `needs_agent_reasoning: true` and records exact fallbacks attempted.

### 5. Local Postcondition Verification & Deterministic Recovery (`src/verify.rs`)
- Verifies 14 predicate types locally (`window_exists`, `window_closed`, `window_focused`, `control_exists`, `control_value_equals`, `control_value_contains`, `document_contains`, `document_equals`, `browser_url_contains`, `browser_url_equals`, `browser_tab_count`, `file_exists`, `element_state`, `tree_changed`).
- Distinguishes `execution_ok` from `verification_ok`.
- Automatically retries only idempotent actions (`is_safe_to_retry()`) unless `allow_non_idempotent: true` is explicitly set; foreground drift guard automatically refocuses the target window before raw input.
