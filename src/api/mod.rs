//! Axum HTTP REST + SSE + WebSocket + HMAC Webhook dispatcher matching VoxTray & FrameTray.

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tower_http::cors::{Any, CorsLayer};

use crate::engine::DeskTrayEngine;
use crate::mcp::{self, McpState};
use crate::models::{
    ActionRequest, DaemonEvent, ElementSelector, RefScope, SafetyMode, SnapshotMode,
};
use crate::plan::ExecutionPlan;
use crate::verify::Postcondition;

#[derive(Clone)]
pub struct ApiState {
    pub engine: DeskTrayEngine,
    pub mcp: McpState,
}

impl ApiState {
    pub fn new(engine: DeskTrayEngine) -> Self {
        let mcp = McpState::new(engine.clone());
        Self { engine, mcp }
    }
}

pub fn build_router(engine: DeskTrayEngine) -> Router {
    let state = ApiState::new(engine.clone());
    let auth_token = engine.config().server.auth_token.clone();

    let api = Router::new()
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/mode", post(set_mode))
        .route("/abort", post(abort))
        .route("/reset", post(reset))
        .route("/windows", get(list_windows))
        .route("/tree", get(desktop_tree))
        .route("/act", post(act))
        .route("/plans/execute", post(execute_plan))
        .route("/executions", get(list_diagnostics))
        .route("/executions/{id}", get(get_execution_diagnostics))
        .route("/executions/{id}/cancel", post(cancel_execution))
        .route("/inspect", post(inspect_target))
        .route("/query", post(query_ui))
        .route("/read", post(read_content))
        .route("/verify", post(verify_checks))
        .route("/context/refresh", post(refresh_context))
        .route("/browser/tabs", get(list_tabs).post(open_tab))
        .route("/browser/tree", get(browser_tree))
        .route("/approvals", get(list_approvals))
        .route("/approvals/{id}/decide", post(decide_approval))
        .route("/audit", get(list_audit))
        .route("/webhooks", get(list_webhooks).post(create_webhook))
        .route("/webhooks/{id}", delete(delete_webhook))
        .route("/stream/sse", get(sse_stream))
        .route("/stream/ws", get(ws_stream))
        .with_state(state.clone());

    let mcp_router = mcp::router(state.mcp.clone());

    let mut router = Router::new()
        .nest("/api/v1", api)
        .merge(mcp_router)
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        );

    if let Some(token) = auth_token {
        let expected = format!("Bearer {token}");
        router = router.layer(middleware::from_fn(move |req: Request, next: Next| {
            let expected = expected.clone();
            async move {
                // Always leave local health probe open.
                if req.uri().path() == "/api/v1/health" {
                    return next.run(req).await;
                }
                let ok = req
                    .headers()
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v == expected)
                    .unwrap_or(false);
                if !ok {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": "missing or invalid bearer token" })),
                    )
                        .into_response();
                }
                next.run(req).await
            }
        }));
    }

    router
}

/// Spawn background task delivering HMAC-SHA256 signed webhook notifications.
pub fn spawn_webhook_dispatcher(engine: DeskTrayEngine) {
    let mut rx = engine.events().subscribe();
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(event) => dispatch_event(&engine, &client, &event).await,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
}

async fn dispatch_event(engine: &DeskTrayEngine, client: &reqwest::Client, event: &DaemonEvent) {
    let hooks = match engine.storage().list_webhooks() {
        Ok(h) => h,
        Err(_) => return,
    };
    let name = event.event_name();
    let payload = match serde_json::to_vec(event) {
        Ok(b) => b,
        Err(_) => return,
    };
    for hook in hooks {
        if !hook.enabled {
            continue;
        }
        if !hook.events.iter().any(|e| e == "*" || e == name) {
            continue;
        }
        let mut mac = match Hmac::<Sha256>::new_from_slice(hook.secret.as_bytes()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        mac.update(&payload);
        let sig = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let res = client
            .post(&hook.url)
            .header("Content-Type", "application/json")
            .header("X-DeskTray-Event", name)
            .header("X-DeskTray-Signature", sig)
            .body(payload.clone())
            .send()
            .await;
        match res {
            Ok(resp) => {
                let _ = engine.storage().record_webhook_delivery(
                    &hook.id,
                    name,
                    Some(resp.status().as_u16()),
                    None,
                );
            }
            Err(e) => {
                let _ = engine.storage().record_webhook_delivery(
                    &hook.id,
                    name,
                    None,
                    Some(&e.to_string()),
                );
            }
        }
    }
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "desktray", "version": env!("CARGO_PKG_VERSION") }))
}

async fn status(State(s): State<ApiState>) -> Json<Value> {
    Json(serde_json::to_value(s.engine.status().await).unwrap_or(Value::Null))
}

#[derive(Deserialize)]
struct ModeBody {
    mode: SafetyMode,
}

async fn set_mode(State(s): State<ApiState>, Json(body): Json<ModeBody>) -> Json<Value> {
    let mode = s.engine.set_safety_mode(body.mode).await;
    Json(json!({ "mode": mode }))
}

#[derive(Deserialize, Default)]
struct AbortBody {
    reason: Option<String>,
}

async fn abort(State(s): State<ApiState>, body: Option<Json<AbortBody>>) -> Json<Value> {
    let reason = body
        .and_then(|b| b.0.reason)
        .unwrap_or_else(|| "API abort requested".into());
    s.engine.trigger_kill_switch(reason.clone()).await;
    Json(json!({ "halted": true, "reason": reason }))
}

async fn reset(State(s): State<ApiState>) -> Json<Value> {
    s.engine.reset_kill_switch().await;
    Json(json!({ "halted": false }))
}

async fn list_windows(State(s): State<ApiState>) -> Response {
    match s.engine.list_windows().await {
        Ok(wins) => Json(json!({ "windows": wins })).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize, Default)]
struct TreeQuery {
    window_id: Option<String>,
    tab_id: Option<String>,
    format: Option<String>,
}

async fn desktop_tree(State(s): State<ApiState>, Query(q): Query<TreeQuery>) -> Response {
    match s.engine.snapshot_desktop(q.window_id.as_deref()).await {
        Ok(snap) => {
            if q.format.as_deref() == Some("text") {
                snap.to_compact_text().into_response()
            } else {
                Json(json!({ "snapshot": snap, "compact": snap.to_compact_text() }))
                    .into_response()
            }
        }
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, e),
    }
}

async fn browser_tree(State(s): State<ApiState>, Query(q): Query<TreeQuery>) -> Response {
    match s.engine.snapshot_browser(q.tab_id.as_deref()).await {
        Ok(snap) => {
            if q.format.as_deref() == Some("text") {
                snap.to_compact_text().into_response()
            } else {
                Json(json!({ "snapshot": snap, "compact": snap.to_compact_text() }))
                    .into_response()
            }
        }
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, e),
    }
}

async fn act(State(s): State<ApiState>, Json(req): Json<ActionRequest>) -> Json<Value> {
    let res = s.engine.execute(req).await;
    Json(serde_json::to_value(res).unwrap_or(Value::Null))
}

async fn execute_plan(State(s): State<ApiState>, Json(plan): Json<ExecutionPlan>) -> Json<Value> {
    let report = s.engine.execute_plan(plan).await;
    Json(serde_json::to_value(report).unwrap_or(Value::Null))
}

#[derive(Deserialize, Default)]
struct DiagQuery {
    limit: Option<usize>,
}

async fn list_diagnostics(State(s): State<ApiState>, Query(q): Query<DiagQuery>) -> Json<Value> {
    Json(s.engine.get_diagnostics(None, q.limit.unwrap_or(20)).await)
}

async fn get_execution_diagnostics(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Json<Value> {
    Json(s.engine.get_diagnostics(Some(&id), 1).await)
}

#[derive(Deserialize, Default)]
struct CancelBody {
    reason: Option<String>,
}

async fn cancel_execution(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    body: Option<Json<CancelBody>>,
) -> Json<Value> {
    let reason = body.and_then(|b| b.0.reason);
    Json(
        s.engine
            .cancel_execution(Some(&id), reason.as_deref())
            .await,
    )
}

#[derive(Deserialize, Default)]
struct InspectBody {
    window_id: Option<String>,
    app: Option<String>,
    session_id: Option<String>,
    #[serde(default)]
    include_snapshot: bool,
    #[serde(default)]
    mode: SnapshotMode,
}

async fn inspect_target(State(s): State<ApiState>, Json(body): Json<InspectBody>) -> Response {
    match s
        .engine
        .inspect_target(
            body.window_id.as_deref(),
            body.app.as_deref(),
            body.session_id.as_deref(),
            body.include_snapshot,
            body.mode,
        )
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize, Default)]
struct QueryUiBody {
    #[serde(flatten)]
    selector: ElementSelector,
    scope: Option<RefScope>,
    window_id: Option<String>,
    tab_id: Option<String>,
    session_id: Option<String>,
    #[serde(default)]
    focused_only: bool,
    #[serde(default)]
    force_refresh: bool,
}

async fn query_ui(State(s): State<ApiState>, Json(body): Json<QueryUiBody>) -> Response {
    match s
        .engine
        .query_ui(
            body.selector,
            body.scope,
            body.window_id.as_deref(),
            body.tab_id.as_deref(),
            body.session_id.as_deref(),
            body.focused_only,
            body.force_refresh,
        )
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize, Default)]
struct ReadContentBody {
    target_ref: Option<String>,
    selector: Option<ElementSelector>,
    window_id: Option<String>,
    tab_id: Option<String>,
    session_id: Option<String>,
}

async fn read_content(State(s): State<ApiState>, Json(body): Json<ReadContentBody>) -> Response {
    match s
        .engine
        .read_content(
            body.target_ref.as_deref(),
            body.selector.as_ref(),
            body.window_id.as_deref(),
            body.tab_id.as_deref(),
            body.session_id.as_deref(),
        )
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct VerifyBody {
    checks: Vec<Postcondition>,
    #[serde(default)]
    window_id: Option<String>,
    #[serde(default)]
    tab_id: Option<String>,
}

async fn verify_checks(State(s): State<ApiState>, Json(body): Json<VerifyBody>) -> Json<Value> {
    let report = s
        .engine
        .verify_postconditions(
            body.checks,
            body.window_id.as_deref(),
            body.tab_id.as_deref(),
        )
        .await;
    Json(serde_json::to_value(report).unwrap_or(Value::Null))
}

#[derive(Deserialize, Default)]
struct RefreshContextBody {
    session_id: Option<String>,
    window_id: Option<String>,
    #[serde(default)]
    include_browser: bool,
}

async fn refresh_context(
    State(s): State<ApiState>,
    body: Option<Json<RefreshContextBody>>,
) -> Json<Value> {
    let b = body.map(|j| j.0).unwrap_or_default();
    Json(
        s.engine
            .refresh_context(
                b.session_id.as_deref(),
                b.window_id.as_deref(),
                b.include_browser,
            )
            .await,
    )
}

async fn list_tabs(State(s): State<ApiState>) -> Response {
    match s.engine.list_browser_tabs().await {
        Ok(tabs) => Json(json!({ "tabs": tabs })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct OpenTabBody {
    url: String,
}

async fn open_tab(State(s): State<ApiState>, Json(body): Json<OpenTabBody>) -> Response {
    match s.engine.open_browser_tab(&body.url).await {
        Ok(tab) => Json(json!({ "tab": tab })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize, Default)]
struct ApprovalsQuery {
    all: Option<bool>,
    limit: Option<usize>,
}

async fn list_approvals(State(s): State<ApiState>, Query(q): Query<ApprovalsQuery>) -> Response {
    let only_pending = !q.all.unwrap_or(false);
    match s.engine.list_approvals(only_pending, q.limit.unwrap_or(50)) {
        Ok(items) => Json(json!({ "approvals": items })).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct DecideBody {
    approve: bool,
    note: Option<String>,
}

async fn decide_approval(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(body): Json<DecideBody>,
) -> Response {
    match s.engine.decide_approval(&id, body.approve, body.note).await {
        Ok((approval, result)) => {
            Json(json!({ "approval": approval, "execution": result })).into_response()
        }
        Err(e) => err_resp(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize, Default)]
struct AuditQuery {
    q: Option<String>,
    limit: Option<usize>,
}

async fn list_audit(State(s): State<ApiState>, Query(q): Query<AuditQuery>) -> Response {
    let limit = q.limit.unwrap_or(50);
    let res = match q.q.as_deref() {
        Some(query) if !query.trim().is_empty() => s.engine.search_audit(query, limit),
        _ => s.engine.list_audit(limit),
    };
    match res {
        Ok(records) => Json(json!({ "audit": records })).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn list_webhooks(State(s): State<ApiState>) -> Response {
    match s.engine.storage().list_webhooks() {
        Ok(hooks) => Json(json!({ "webhooks": hooks })).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct CreateWebhookBody {
    url: String,
    secret: String,
    #[serde(default)]
    events: Vec<String>,
}

async fn create_webhook(
    State(s): State<ApiState>,
    Json(body): Json<CreateWebhookBody>,
) -> Response {
    match s.engine.create_webhook(body.url, body.secret, body.events) {
        Ok(hook) => (StatusCode::CREATED, Json(json!({ "webhook": hook }))).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, e),
    }
}

async fn delete_webhook(State(s): State<ApiState>, Path(id): Path<String>) -> Response {
    match s.engine.storage().delete_webhook(&id) {
        Ok(true) => Json(json!({ "deleted": true, "id": id })).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn sse_stream(
    State(s): State<ApiState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = s.engine.events().subscribe();
    let out = futures_util::stream::unfold(rx, |mut r| async move {
        loop {
            match r.recv().await {
                Ok(ev) => {
                    let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                    let item = Event::default().event(ev.event_name()).data(data);
                    return Some((Ok(item), r));
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(out).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn ws_stream(State(s): State<ApiState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| handle_ws(s.engine, socket))
}

async fn handle_ws(engine: DeskTrayEngine, mut socket: WebSocket) {
    let mut rx = engine.events().subscribe();
    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(event) => {
                        let txt = serde_json::to_string(&event).unwrap_or_default();
                        if socket.send(WsMessage::Text(txt.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(WsMessage::Ping(p))) => {
                        if socket.send(WsMessage::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn err_resp(code: StatusCode, err: anyhow::Error) -> Response {
    (code, Json(json!({ "error": err.to_string() }))).into_response()
}
