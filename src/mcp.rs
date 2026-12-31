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
use crate::models::{ActionKind, ActionRequest, SafetyMode};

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
        json!({
            "name": "desktray_status",
            "description": "Return DeskTray status: backend, safety mode, kill-switch state, CDP & FrameTray reachability, and pending approvals.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "desktray_list_windows",
            "description": "List visible top-level OS windows with handle IDs, titles, process names, and bounds.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "desktray_snapshot_window",
            "description": "Capture a compact, token-efficient UIA3 ref-indexed action graph (@e1, @e2, ...) for the active or specified window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Optional window ID from desktray_list_windows. Defaults to foreground window." }
                }
            }
        }),
        json!({
            "name": "desktray_act",
            "description": "Execute a desktop or browser action (click, type_text, set_value, invoke, press_keys, scroll, focus_window, close_window, browser_click, browser_type, browser_navigate) through DeskTray's safety policy and FrameTray verification.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string" },
                    "target_ref": { "type": "string", "description": "Element ref from snapshot (@eN for desktop, @wN for Chrome CDP)." },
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
                    "tab_id": { "type": "string" }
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
        "desktray_status" => Ok(serde_json::to_value(engine.status().await)?),
        "desktray_list_windows" => Ok(json!({ "windows": engine.list_windows().await? })),
        "desktray_snapshot_window" => {
            let wid = args.get("window_id").and_then(Value::as_str);
            let snap = engine.snapshot_desktop(wid).await?;
            Ok(json!({
                "snapshot_id": snap.snapshot_id,
                "target_id": snap.target_id,
                "title": snap.title,
                "tree_hash": snap.tree_hash,
                "compact": snap.to_compact_text(),
                "nodes": snap.nodes,
            }))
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
            let req = ActionRequest {
                action: ActionKind::OpenApp,
                target_ref: None,
                window_id: None,
                tab_id: None,
                text: None,
                app: Some(app),
                url: None,
                args: app_args,
                x: None,
                y: None,
                delta_y: None,
                dry_run,
                reason: None,
                skip_verify: false,
                approved_id: None,
            };
            Ok(serde_json::to_value(engine.execute(req).await)?)
        }
        "desktray_open_url" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .map(str::to_string)
                .context("missing 'url'")?;
            let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
            let req = ActionRequest {
                action: ActionKind::OpenUrl,
                target_ref: None,
                window_id: None,
                tab_id: None,
                text: None,
                app: None,
                url: Some(url),
                args: vec![],
                x: None,
                y: None,
                delta_y: None,
                dry_run,
                reason: None,
                skip_verify: false,
                approved_id: None,
            };
            Ok(serde_json::to_value(engine.execute(req).await)?)
        }
        "desktray_browser_tabs" => Ok(json!({ "tabs": engine.list_browser_tabs().await? })),
        "desktray_browser_snapshot" => {
            let tab_id = args.get("tab_id").and_then(Value::as_str);
            let snap = engine.snapshot_browser(tab_id).await?;
            Ok(json!({
                "snapshot_id": snap.snapshot_id,
                "target_id": snap.target_id,
                "title": snap.title,
                "tree_hash": snap.tree_hash,
                "compact": snap.to_compact_text(),
                "nodes": snap.nodes,
            }))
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
