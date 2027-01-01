//! Native JSON-RPC 2.0 MCP server mirroring VoxTray & FrameTray's dual-transport design.
//!
//! Supports:
//! - Streamable HTTP (`POST /mcp`, `GET /mcp` SSE notifications, `DELETE /mcp`)
//! - Standalone stdio (`run_stdio_standalone`) driving `DeskTrayEngine` directly
//! - Stdio-to-HTTP bridge (`run_stdio_bridge`) proxying JSON-RPC lines to a running daemon

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::engine::DeskTrayEngine;
use crate::models::{
    ActionKind, ActionRequest, ElementSelector, RefScope, SafetyMode, SnapshotMode, SnapshotRequest,
};
use crate::plan::ExecutionPlan;
use crate::verify::Postcondition;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const HEADER_MCP_SESSION_ID: &str = "mcp-session-id";

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;
const ERR_RESOURCE_NOT_FOUND: i64 = -32002;

#[derive(Clone)]
pub struct McpState {
    engine: DeskTrayEngine,
    sessions: Arc<RwLock<HashMap<String, HashSet<String>>>>,
}

impl McpState {
    pub fn new(engine: DeskTrayEngine) -> Self {
        Self {
            engine,
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn engine(&self) -> &DeskTrayEngine {
        &self.engine
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

pub fn router(state: McpState) -> Router {
    Router::new()
        .route("/mcp", post(http_post).get(http_get_sse).delete(http_delete))
        .with_state(state)
}

async fn http_post(
    State(state): State<McpState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let req: JsonRpcRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(JsonRpcResponse::err(Value::Null, ERR_PARSE, format!("parse error: {e}"))),
            )
                .into_response();
        }
    };
    let incoming_sid = headers
        .get(HEADER_MCP_SESSION_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let is_init = req.method == "initialize";
    let (resp, out_sid) = handle_request(&state, req, incoming_sid).await;

    match resp {
        None => StatusCode::ACCEPTED.into_response(),
        Some(r) => {
            let mut http_resp = Json(r).into_response();
            if is_init {
                if let Some(sid) = out_sid {
                    if let Ok(hv) = HeaderValue::from_str(&sid) {
                        http_resp.headers_mut().insert(HEADER_MCP_SESSION_ID, hv);
                    }
                }
            }
            http_resp
        }
    }
}

async fn http_get_sse(
    State(state): State<McpState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.engine.events().subscribe();
    let stream = futures_util::stream::unfold(rx, |mut r| async move {
        loop {
            match r.recv().await {
                Ok(ev) => {
                    let note = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/desktray/event",
                        "params": ev,
                    });
                    let item = Event::default().data(note.to_string());
                    return Some((Ok(item), r));
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn http_delete(State(state): State<McpState>, headers: HeaderMap) -> StatusCode {
    if let Some(sid) = headers
        .get(HEADER_MCP_SESSION_ID)
        .and_then(|v| v.to_str().ok())
    {
        state.sessions.write().await.remove(sid);
    }
    StatusCode::NO_CONTENT
}

/// Run MCP directly over stdin/stdout without starting an HTTP server.
pub async fn run_stdio_standalone(engine: DeskTrayEngine) -> Result<()> {
    let state = McpState::new(engine);
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let mut stdout = tokio::io::stdout();
    let mut sid = None;

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(req) => {
                let (r, new_sid) = handle_request(&state, req, sid.clone()).await;
                if new_sid.is_some() {
                    sid = new_sid;
                }
                r
            }
            Err(e) => Some(JsonRpcResponse::err(
                Value::Null,
                ERR_PARSE,
                format!("parse error: {e}"),
            )),
        };
        if let Some(r) = resp {
            let mut out = serde_json::to_string(&r)?;
            out.push('\n');
            stdout.write_all(out.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

/// Proxy MCP stdio JSON-RPC messages to a running DeskTray HTTP daemon (`POST /mcp`).
pub async fn run_stdio_bridge(base_url: &str, auth_token: Option<&str>) -> Result<()> {
    let endpoint = format!("{}/mcp", base_url.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let mut stdout = tokio::io::stdout();
    let mut sid: Option<String> = None;

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut req = client
            .post(&endpoint)
            .header("Content-Type", "application/json")
            .body(trimmed.to_string());
        if let Some(tok) = auth_token {
            req = req.bearer_auth(tok);
        }
        if let Some(ref s) = sid {
            req = req.header(HEADER_MCP_SESSION_ID, s);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("failed reaching DeskTray MCP at {endpoint}"))?;
        if let Some(h) = resp
            .headers()
            .get(HEADER_MCP_SESSION_ID)
            .and_then(|v| v.to_str().ok())
        {
            sid = Some(h.to_string());
        }
        if resp.status() == reqwest::StatusCode::ACCEPTED {
            continue;
        }
        let body = resp.text().await?;
        if !body.trim().is_empty() {
            stdout.write_all(body.trim_end().as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

async fn handle_request(
    state: &McpState,
    req: JsonRpcRequest,
    sid: Option<String>,
) -> (Option<JsonRpcResponse>, Option<String>) {
    if req.jsonrpc != "2.0" {
        return (
            Some(JsonRpcResponse::err(
                req.id.unwrap_or(Value::Null),
                ERR_INVALID_REQUEST,
                "jsonrpc must be '2.0'",
            )),
            sid,
        );
    }

    // Notifications carry no `id` and expect no reply.
    let Some(id) = req.id else {
        return (None, sid);
    };

    let params = req.params.unwrap_or_else(|| json!({}));

    match req.method.as_str() {
        "initialize" => {
            let new_sid = sid.unwrap_or_else(|| Uuid::new_v4().to_string());
            state.sessions.write().await.entry(new_sid.clone()).or_default();
            let result = json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                    "prompts": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "desktray",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            (Some(JsonRpcResponse::ok(id, result)), Some(new_sid))
        }
        "ping" => (Some(JsonRpcResponse::ok(id, json!({}))), sid),
        "tools/list" => (
            Some(JsonRpcResponse::ok(id, json!({ "tools": tool_definitions() }))),
            sid,
        ),
        "tools/call" => {
            let name = match params.get("name").and_then(Value::as_str) {
                Some(n) => n,
                None => {
                    return (
                        Some(JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "missing tool 'name'")),
                        sid,
                    )
                }
            };
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match call_tool(state.engine(), name, args).await {
                Ok(val) => (
                    Some(JsonRpcResponse::ok(
                        id,
                        json!({
                            "content": [{
                                "type": "text",
                                "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                            }],
                            "structuredContent": val
                        }),
                    )),
                    sid,
                ),
                Err(e) => (
                    Some(JsonRpcResponse::ok(
                        id,
                        json!({
                            "isError": true,
                            "content": [{ "type": "text", "text": e.to_string() }]
                        }),
                    )),
                    sid,
                ),
            }
        }
        "resources/list" => (
            Some(JsonRpcResponse::ok(
                id,
                json!({
                    "resources": [
                        {
                            "uri": "desktray://status",
                            "name": "DeskTray Status",
                            "mimeType": "application/json"
                        },
                        {
                            "uri": "desktray://windows",
                            "name": "Open Windows",
                            "mimeType": "application/json"
                        },
                        {
                            "uri": "desktray://approvals/pending",
                            "name": "Pending Approvals",
                            "mimeType": "application/json"
                        },
                        {
                            "uri": "desktray://audit/recent",
                            "name": "Recent Audit Log",
                            "mimeType": "application/json"
                        },
                        {
                            "uri": "desktray://diagnostics/recent",
                            "name": "Recent Execution Diagnostics & Cache Metrics",
                            "mimeType": "application/json"
                        }
                    ]
                }),
            )),
            sid,
        ),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            let data = match uri {
                "desktray://status" => Ok(serde_json::to_value(state.engine.status().await).unwrap()),
                "desktray://windows" => state
                    .engine
                    .list_windows()
                    .await
                    .map(|w| json!({ "windows": w })),
                "desktray://approvals/pending" => state
                    .engine
                    .list_approvals(true, 50)
                    .map(|a| json!({ "approvals": a })),
                "desktray://audit/recent" => state
                    .engine
                    .list_audit(50)
                    .map(|a| json!({ "audit": a })),
                "desktray://diagnostics/recent" => Ok(state.engine.get_diagnostics(None, 20).await),
                _ => {
                    return (
                        Some(JsonRpcResponse::err(
                            id,
                            ERR_RESOURCE_NOT_FOUND,
                            format!("unknown resource '{uri}'"),
                        )),
                        sid,
                    )
                }
            };
            match data {
                Ok(val) => (
                    Some(JsonRpcResponse::ok(
                        id,
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "application/json",
                                "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                            }]
                        }),
                    )),
                    sid,
                ),
                Err(e) => (
                    Some(JsonRpcResponse::err(id, ERR_INTERNAL, e.to_string())),
                    sid,
                ),
            }
        }
        "prompts/list" => (
            Some(JsonRpcResponse::ok(
                id,
                json!({
                    "prompts": [
                        {
                            "name": "execute_workflow_plan",
                            "description": "Inspect target app capabilities and execute a multi-step desktop workflow in a single local plan with postconditions and zero unnecessary screenshots."
                        },
                        {
                            "name": "operate_window",
                            "description": "Inspect a Windows app with a compact @e ref graph and act safely step-by-step."
                        },
                        {
                            "name": "browse_and_click",
                            "description": "Open or navigate a Chrome tab via raw CDP, read its @w action graph, and click elements."
                        }
                    ]
                }),
            )),
            sid,
        ),
        other => (
            Some(JsonRpcResponse::err(
                id,
                ERR_METHOD_NOT_FOUND,
                format!("method not found: {other}"),
            )),
            sid,
        ),
    }
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        // --- High-level composable vNext tools (preferred for low-latency batch automation) ---
        json!({
            "name": "desktray_execute_plan",
            "description": "Execute a structured multi-step desktop/browser action plan locally in ONE invocation with step dependencies, conditionals, variable interpolation, local postcondition verification, safe retries, and concise structured reporting (no intermediate LLM calls, zero unnecessary screenshots).",
            "inputSchema": {
                "type": "object",
                "required": ["actions"],
                "properties": {
                    "plan_id": { "type": "string" },
                    "session_id": { "type": "string", "description": "Session ID for persistent @e/@w reference reuse across calls." },
                    "application": { "type": "string", "description": "Target application name/hint for foreground safety guard and default ensure_app_open." },
                    "window_id": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "stop_on_failure": { "type": "boolean", "default": true },
                    "timeout_ms": { "type": "integer" },
                    "visual_policy": { "type": "string", "enum": ["never", "on_failure", "checkpoints", "every_action"] },
                    "guard_foreground": { "type": "boolean" },
                    "dry_run": { "type": "boolean" },
                    "approved_id": { "type": "string" },
                    "initial_vars": { "type": "object" },
                    "actions": {
                        "type": "array",
                        "description": "Ordered list of plan steps with id, action (or type), target_ref/selector, depends_on, condition, preconditions, postconditions, retry, timeout_ms, save_output_as.",
                        "items": { "type": "object" }
                    }
                }
            }
        }),
        json!({
            "name": "desktray_inspect",
            "description": "Inspect an application or window: returns process ownership, available automation mechanisms (uia3, win32, cdp, keyboard_mouse), supported UIA3 patterns, recommended strategy tier, and optional targeted snapshot (omits verbose UI trees by default).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string" },
                    "app": { "type": "string", "description": "App process name or title substring (e.g. 'notepad', 'chrome')." },
                    "session_id": { "type": "string" },
                    "include_snapshot": { "type": "boolean", "default": false },
                    "mode": { "type": "string", "enum": ["full", "subtree", "focused", "element", "incremental"], "default": "focused" }
                }
            }
        }),
        json!({
            "name": "desktray_read_content",
            "description": "Read active document, control, or browser page text content directly via semantic UIA3 TextPattern/ValuePattern or CDP without screenshots or full tree dumps.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_ref": { "type": "string" },
                    "selector": { "type": "object" },
                    "window_id": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "session_id": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "desktray_query_ui",
            "description": "Query targeted UI controls by role, name, name_contains, automation_id, class_name, or focused_only without returning the entire UI tree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ref_id": { "type": "string" },
                    "role": { "type": "string" },
                    "name": { "type": "string" },
                    "name_contains": { "type": "string" },
                    "automation_id": { "type": "string" },
                    "class_name": { "type": "string" },
                    "index": { "type": "integer" },
                    "scope": { "type": "string", "enum": ["desktop", "browser"] },
                    "window_id": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "session_id": { "type": "string" },
                    "focused_only": { "type": "boolean", "default": false },
                    "force_refresh": { "type": "boolean", "default": false }
                }
            }
        }),
        json!({
            "name": "desktray_refresh_context",
            "description": "Refresh or invalidate cached @e/@w references, snapshots, and optional browser CDP tab caches for a session or window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "include_browser": { "type": "boolean", "default": true }
                }
            }
        }),
        json!({
            "name": "desktray_verify",
            "description": "Verify one or more local postconditions (window_exists, window_closed, window_focused, control_exists, control_value_equals, document_contains, document_equals, browser_url_contains, browser_tab_count, file_exists, element_state) without taking screenshots.",
            "inputSchema": {
                "type": "object",
                "required": ["checks"],
                "properties": {
                    "checks": { "type": "array", "items": { "type": "object" } },
                    "window_id": { "type": "string" },
                    "tab_id": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "desktray_cancel_execution",
            "description": "Cancel an active batch execution by execution_id (or cancel all active executions if omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "execution_id": { "type": "string" },
                    "reason": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "desktray_diagnostics",
            "description": "Retrieve structured execution trace, strategy telemetry, UIA call counts, and session cache metrics for an execution_id or recent executions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "execution_id": { "type": "string" },
                    "limit": { "type": "integer", "default": 10 }
                }
            }
        }),
        // --- Core v0.1 tools preserved for 100% backward compatibility ---
        json!({
            "name": "desktray_status",
            "description": "Return DeskTray status: backend, safety mode, kill-switch state, active sessions/executions, visual policy, CDP & FrameTray reachability, and pending approvals.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "desktray_list_windows",
            "description": "List visible top-level OS windows with handle IDs, titles, process names, and bounds.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "desktray_snapshot_window",
            "description": "Capture a compact, token-efficient UIA3 ref-indexed action graph (@e1, @e2, ...) for the active or specified window. Supports targeted mode (full, subtree, focused, element, incremental) and compact-only output.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Optional window ID from desktray_list_windows. Defaults to foreground window." },
                    "session_id": { "type": "string" },
                    "mode": { "type": "string", "enum": ["full", "subtree", "focused", "element", "incremental"] },
                    "force_refresh": { "type": "boolean" },
                    "include_nodes": { "type": "boolean", "description": "Include raw JSON nodes array alongside compact text (default true for compatibility; set false for minimal tokens)." }
                }
            }
        }),
        json!({
            "name": "desktray_act",
            "description": "Execute a single desktop or browser action through DeskTray's adaptive 3-tier strategy and local safety policy.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string" },
                    "target_ref": { "type": "string", "description": "Element ref from snapshot (@eN for desktop, @wN for Chrome CDP)." },
                    "selector": { "type": "object", "description": "Optional semantic selector (role, name, automation_id) to act without a prior full snapshot." },
                    "session_id": { "type": "string" },
                    "window_id": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "text": { "type": "string" },
                    "app": { "type": "string" },
                    "url": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "delta_y": { "type": "integer" },
                    "dry_run": { "type": "boolean" },
                    "reason": { "type": "string" },
                    "skip_verify": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "desktray_open_app",
            "description": "Launch an allowlisted Windows desktop application (e.g. chrome, outlook, notepad, code).",
            "inputSchema": {
                "type": "object",
                "required": ["app"],
                "properties": {
                    "app": { "type": "string" },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "dry_run": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "desktray_open_url",
            "description": "Open an http/https URL in the default browser.",
            "inputSchema": {
                "type": "object",
                "required": ["url"],
                "properties": {
                    "url": { "type": "string" },
                    "dry_run": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "desktray_browser_tabs",
            "description": "List open Chrome page tabs via raw CDP (no Playwright/Node).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "desktray_browser_snapshot",
            "description": "Capture a compact Accessibility.getFullAXTree snapshot (@w1, @w2, ...) from a Chrome tab over raw CDP.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": { "type": "string" },
                    "session_id": { "type": "string" },
                    "force_refresh": { "type": "boolean" },
                    "include_nodes": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "desktray_list_approvals",
            "description": "List queued human-in-the-loop approval requests paused by DeskTray's confirm safety policy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "all": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "desktray_decide_approval",
            "description": "Approve (and immediately execute) or reject a pending DeskTray approval request.",
            "inputSchema": {
                "type": "object",
                "required": ["id", "approve"],
                "properties": {
                    "id": { "type": "string" },
                    "approve": { "type": "boolean" },
                    "note": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "desktray_set_mode",
            "description": "Switch DeskTray's safety mode: 'observe' (read-only), 'confirm' (default), or 'execute'.",
            "inputSchema": {
                "type": "object",
                "required": ["mode"],
                "properties": {
                    "mode": { "type": "string", "enum": ["observe", "confirm", "execute"] }
                }
            }
        }),
        json!({
            "name": "desktray_abort",
            "description": "Trigger the global kill switch to immediately cancel active actions and halt mutations.",
            "inputSchema": {
                "type": "object",
                "properties": { "reason": { "type": "string" } }
            }
        }),
        json!({
            "name": "desktray_reset",
            "description": "Clear the halted kill-switch state so DeskTray resumes accepting actions.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "desktray_audit_search",
            "description": "Full-text search DeskTray's local SQLite FTS5 action audit journal.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
    ]
}

async fn call_tool(engine: &DeskTrayEngine, name: &str, args: Value) -> Result<Value> {
    match name {
        "desktray_execute_plan" => {
            let plan: ExecutionPlan = serde_json::from_value(args)?;
            let report = engine.execute_plan(plan).await;
            Ok(serde_json::to_value(report)?)
        }
        "desktray_inspect" => {
            let wid = args.get("window_id").and_then(Value::as_str);
            let app = args.get("app").and_then(Value::as_str);
            let sid = args.get("session_id").and_then(Value::as_str);
            let include_snap = args
                .get("include_snapshot")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mode: SnapshotMode = args
                .get("mode")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or(SnapshotMode::Focused);
            engine
                .inspect_target(wid, app, sid, include_snap, mode)
                .await
        }
        "desktray_read_content" => {
            let target_ref = args.get("target_ref").and_then(Value::as_str);
            let selector: Option<ElementSelector> = args
                .get("selector")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok());
            let wid = args.get("window_id").and_then(Value::as_str);
            let tid = args.get("tab_id").and_then(Value::as_str);
            let sid = args.get("session_id").and_then(Value::as_str);
            engine
                .read_content(target_ref, selector.as_ref(), wid, tid, sid)
                .await
        }
        "desktray_query_ui" => {
            let selector: ElementSelector = serde_json::from_value(args.clone()).unwrap_or_default();
            let scope: Option<RefScope> = args
                .get("scope")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok());
            let wid = args.get("window_id").and_then(Value::as_str);
            let tid = args.get("tab_id").and_then(Value::as_str);
            let sid = args.get("session_id").and_then(Value::as_str);
            let focused_only = args
                .get("focused_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let force_refresh = args
                .get("force_refresh")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            engine
                .query_ui(selector, scope, wid, tid, sid, focused_only, force_refresh)
                .await
        }
        "desktray_refresh_context" => {
            let sid = args.get("session_id").and_then(Value::as_str);
            let wid = args.get("window_id").and_then(Value::as_str);
            let include_browser = args
                .get("include_browser")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(engine.refresh_context(sid, wid, include_browser).await)
        }
        "desktray_verify" => {
            let checks: Vec<Postcondition> = serde_json::from_value(
                args.get("checks")
                    .cloned()
                    .context("missing 'checks' array")?,
            )?;
            let wid = args.get("window_id").and_then(Value::as_str);
            let tid = args.get("tab_id").and_then(Value::as_str);
            let report = engine.verify_postconditions(checks, wid, tid).await;
            Ok(serde_json::to_value(report)?)
        }
        "desktray_cancel_execution" => {
            let eid = args.get("execution_id").and_then(Value::as_str);
            let reason = args.get("reason").and_then(Value::as_str);
            Ok(engine.cancel_execution(eid, reason).await)
        }
        "desktray_diagnostics" => {
            let eid = args.get("execution_id").and_then(Value::as_str);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
            Ok(engine.get_diagnostics(eid, limit).await)
        }
        "desktray_status" => Ok(serde_json::to_value(engine.status().await)?),
        "desktray_list_windows" => Ok(json!({ "windows": engine.list_windows().await? })),
        "desktray_snapshot_window" => {
            let wid = args.get("window_id").and_then(Value::as_str).map(String::from);
            let sid = args.get("session_id").and_then(Value::as_str).map(String::from);
            let mode: SnapshotMode = args
                .get("mode")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or(SnapshotMode::Full);
            let force_refresh = args
                .get("force_refresh")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include_nodes = args
                .get("include_nodes")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let snap = engine
                .snapshot_desktop_scoped(SnapshotRequest {
                    window_id: wid,
                    session_id: sid,
                    mode,
                    force_refresh,
                    ..Default::default()
                })
                .await?;
            let mut out = json!({
                "snapshot_id": snap.snapshot_id,
                "target_id": snap.target_id,
                "title": snap.title,
                "tree_hash": snap.tree_hash,
                "scope_mode": snap.scope_mode,
                "from_cache": snap.from_cache,
                "uia_calls": snap.uia_calls,
                "compact": snap.to_compact_text(),
            });
            if include_nodes {
                out["nodes"] = serde_json::to_value(snap.nodes)?;
            }
            Ok(out)
        }
        "desktray_act" => {
            let req: ActionRequest = serde_json::from_value(args)?;
            Ok(serde_json::to_value(engine.execute(req).await)?)
        }
        "desktray_open_app" => {
            let app = args
                .get("app")
                .and_then(Value::as_str)
                .map(str::to_string)
                .context("missing 'app'")?;
            let app_args: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
            let mut req = ActionRequest::simple(ActionKind::OpenApp);
            req.app = Some(app);
            req.args = app_args;
            req.dry_run = dry_run;
            Ok(serde_json::to_value(engine.execute(req).await)?)
        }
        "desktray_open_url" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .map(str::to_string)
                .context("missing 'url'")?;
            let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
            let mut req = ActionRequest::simple(ActionKind::OpenUrl);
            req.url = Some(url);
            req.dry_run = dry_run;
            Ok(serde_json::to_value(engine.execute(req).await)?)
        }
        "desktray_browser_tabs" => Ok(json!({ "tabs": engine.list_browser_tabs().await? })),
        "desktray_browser_snapshot" => {
            let tab_id = args.get("tab_id").and_then(Value::as_str);
            let sid = args.get("session_id").and_then(Value::as_str);
            let force_refresh = args
                .get("force_refresh")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include_nodes = args
                .get("include_nodes")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let snap = engine
                .snapshot_browser_scoped(tab_id, sid, force_refresh)
                .await?;
            let mut out = json!({
                "snapshot_id": snap.snapshot_id,
                "target_id": snap.target_id,
                "title": snap.title,
                "tree_hash": snap.tree_hash,
                "from_cache": snap.from_cache,
                "compact": snap.to_compact_text(),
            });
            if include_nodes {
                out["nodes"] = serde_json::to_value(snap.nodes)?;
            }
            Ok(out)
        }
        "desktray_list_approvals" => {
            let only_pending = !args.get("all").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!({ "approvals": engine.list_approvals(only_pending, 50)? }))
        }
        "desktray_decide_approval" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .context("missing 'id'")?;
            let approve = args
                .get("approve")
                .and_then(Value::as_bool)
                .context("missing 'approve'")?;
            let note = args.get("note").and_then(Value::as_str).map(str::to_string);
            let (approval, execution) = engine.decide_approval(id, approve, note).await?;
            Ok(json!({ "approval": approval, "execution": execution }))
        }
        "desktray_set_mode" => {
            let mode: SafetyMode = args
                .get("mode")
                .and_then(Value::as_str)
                .context("missing 'mode'")?
                .parse()
                .map_err(|e: String| anyhow::anyhow!(e))?;
            Ok(json!({ "mode": engine.set_safety_mode(mode).await }))
        }
        "desktray_abort" => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("MCP abort requested");
            engine.trigger_kill_switch(reason).await;
            Ok(json!({ "halted": true, "reason": reason }))
        }
        "desktray_reset" => {
            engine.reset_kill_switch().await;
            Ok(json!({ "halted": false }))
        }
        "desktray_audit_search" => {
            let q = args.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
            let items = if q.trim().is_empty() {
                engine.list_audit(limit)?
            } else {
                engine.search_audit(q, limit)?
            };
            Ok(json!({ "audit": items }))
        }
        other => anyhow::bail!("unknown tool '{other}'"),
    }
}
