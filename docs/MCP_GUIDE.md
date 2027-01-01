# DeskTray MCP & Workflow Guide

DeskTray exposes a native JSON-RPC 2.0 MCP server over Streamable HTTP (`http://127.0.0.1:4831/mcp`) and stdio (`desktray mcp` or `desktray mcp --bridge`).

---

## Recommended Agent Loop (Minimal LLM Round Trips)

Instead of calling `desktray_snapshot_window` and `desktray_act` one click at a time:

1. **Discover capabilities (optional, concise):** Call `desktray_inspect` or `desktray_query_ui` to identify the target application's window ID, mechanisms (`uia3`, `cdp`, `win32`), and specific control refs.
2. **Execute a multi-step plan locally:** Submit an `ExecutionPlan` to `desktray_execute_plan` containing all deterministic steps, dependencies, conditionals, and local postconditions.
3. **Inspect concise report:** Check `status`, `summary`, `outputs`, and `needs_agent_reasoning`. Only invoke another reasoning turn if `needs_agent_reasoning: true` (unexpected state, approval needed, or visual fallback required).

---

## Composable High-Performance MCP Tools (vNext)

| Tool | Purpose |
| :--- | :--- |
| `desktray_execute_plan` | Execute a multi-action plan locally with DAG dependencies, conditionals, `{{var}}` interpolation, local pre/postconditions, retries, timeouts, and concise structured report. |
| `desktray_inspect` | Return application ownership (`pid`, `process_name`, `class_name`), available mechanisms (`uia3`, `cdp`, `win32`, `keyboard_mouse`), supported UIA3 patterns, and optional targeted snapshot (no verbose tree dump by default). |
| `desktray_read_content` | Read document, control, or browser page text semantically (`TextPattern` / `ValuePattern` / CDP `Runtime.evaluate`) without screenshots. |
| `desktray_query_ui` | Filter UI elements by `role`, `name`, `name_contains`, `automation_id`, `class_name`, or `focused_only` without dumping the full accessibility tree. |
| `desktray_refresh_context` | Invalidate cached `@e`/`@w` refs, snapshots, and optional browser CDP tab caches for a session or window. |
| `desktray_verify` | Run local postcondition checks (`window_exists`, `window_closed`, `document_contains`, `browser_url_contains`, `browser_tab_count`, `file_exists`, `element_state`, etc.) locally with zero LLM calls. |
| `desktray_cancel_execution` | Cancel an active plan execution by `execution_id` (or all active executions). |
| `desktray_diagnostics` | Retrieve full execution trace, strategy tier records, UIA call counts, and session cache metrics. |

All 14 original `v0.1` tools (`desktray_status`, `desktray_list_windows`, `desktray_snapshot_window`, `desktray_act`, `desktray_open_app`, `desktray_open_url`, `desktray_browser_tabs`, `desktray_browser_snapshot`, `desktray_list_approvals`, `desktray_decide_approval`, `desktray_set_mode`, `desktray_abort`, `desktray_reset`, `desktray_audit_search`) remain 100% backward compatible.

---

## Example 1: Notepad Multi-Step Plan (1 MCP Call, 0 Screenshots)

```json
{
  "plan_id": "notepad-note",
  "session_id": "session-123",
  "application": "notepad",
  "visual_policy": "on_failure",
  "actions": [
    {
      "id": "step-1",
      "action": "ensure_app_open",
      "postconditions": [
        { "type": "window_exists", "app_or_title": "notepad" }
      ]
    },
    {
      "id": "step-2",
      "action": "read_content",
      "depends_on": ["step-1"],
      "save_output_as": "previous_doc"
    },
    {
      "id": "step-3",
      "action": "press_keys",
      "text": "ctrl+t",
      "depends_on": ["step-2"]
    },
    {
      "id": "step-4",
      "action": "type_text",
      "text": "Hello Jarvis",
      "depends_on": ["step-3"],
      "postconditions": [
        { "type": "document_contains", "expected": "Hello Jarvis" }
      ]
    }
  ]
}
```

## Example 2: Chrome Pooled CDP Tab Cleanup & Bookmark Plan

```json
{
  "plan_id": "chrome-github",
  "session_id": "session-browser",
  "application": "chrome",
  "actions": [
    {
      "id": "s1",
      "action": "ensure_app_open",
      "postconditions": [{ "type": "window_exists", "app_or_title": "chrome" }]
    },
    {
      "id": "s2",
      "action": "browser_close_other_tabs",
      "depends_on": ["s1"],
      "postconditions": [{ "type": "browser_tab_count", "exact": 1 }]
    },
    {
      "id": "s3",
      "action": "browser_navigate",
      "url": "https://github.com",
      "depends_on": ["s2"],
      "postconditions": [{ "type": "browser_url_contains", "substring": "github.com" }]
    },
    {
      "id": "s4",
      "action": "browser_bookmark",
      "depends_on": ["s3"]
    }
  ]
}
```

---

## Troubleshooting

- **Stale `@eN` / `@wN` reference errors:** DeskTray automatically reacquires stale refs by `RuntimeId -> AutomationId -> Role+Name`. If a window closed or its DOM completely rebuilt, call `desktray_refresh_context` followed by `desktray_query_ui` or `desktray_snapshot_window`.
- **Plan returned `waiting_approval`:** In `confirm` mode, any sensitive step (`close_window`, `browser_close_other_tabs`, risky button labels like `Send`/`Delete`/`Pay`) pauses the entire plan before executing Step 1. Inspect pending items via `desktray_list_approvals` and approve/reject via `desktray_decide_approval` (or re-submit with `approved_id` / switch to `execute` mode where appropriate).
- **Chrome CDP unreachable:** Verify Chrome was started with `--remote-debugging-port=<port>` and a dedicated `--user-data-dir`. Note that even when CDP is unavailable, `browser_navigate`, `browser_new_tab`, `browser_close_tab`, `browser_bookmark`, and `browser_read_page` automatically fall back to Tier 2 UIA3 / keyboard shortcuts.
- **Custom-rendered / Direct3D / OpenGL apps (`tier3_visual_fallback`):** When `needs_agent_reasoning: true` with `tier: "visual_fallback"`, DeskTray detected a control with no UIA patterns or bounding box. Query FrameTray's MCP server for visual evidence and then issue targeted coordinate actions (`click_point`) if needed.
- **Kill switch (`Ctrl+Shift+F12`):** Immediately aborts any running plan or action and halts mutations until `desktray_reset` (or tray **Resume**) is called.
