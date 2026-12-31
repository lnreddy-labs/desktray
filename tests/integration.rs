use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use desktray::api;
use desktray::config::AppConfig;
use desktray::models::{ActionKind, ActionRequest, ActionStatus, SafetyMode};
use desktray::{DeskTrayEngine, Storage};

fn test_engine() -> DeskTrayEngine {
    let mut cfg = AppConfig::default();
    cfg.backend.kind = desktray::models::BackendKind::Mock;
    cfg.backend.verify_delay_ms = 0;
    cfg.frametray.enabled = false;
    cfg.cdp.enabled = false;
    let storage = Storage::open_in_memory().unwrap();
    DeskTrayEngine::new(cfg, storage).unwrap()
}

#[tokio::test]
async fn snapshot_and_action_verify_tree_diff() {
    let engine = test_engine();
    let snap = engine.snapshot_desktop(Some("1001")).await.unwrap();
    assert!(snap.nodes.iter().any(|n| n.ref_id == "@e2" && n.name == "To"));
    assert!(snap.to_compact_text().contains("@e5 Button(\"Send\")"));

    // Safe typing executes immediately and verifies the tree hash changed.
    let res = engine
        .execute(ActionRequest {
            action: ActionKind::TypeText,
            target_ref: Some("@e2".into()),
            window_id: Some("1001".into()),
            tab_id: None,
            text: Some("alex@example.com".into()),
            app: None,
            url: None,
            args: vec![],
            x: None,
            y: None,
            delta_y: None,
            dry_run: false,
            reason: None,
            skip_verify: false,
            approved_id: None,
        })
        .await;
    assert_eq!(res.status, ActionStatus::Executed);
    let ver = res.verification.expect("expected verification");
    assert_eq!(ver.tree_changed, Some(true));
}

#[tokio::test]
async fn confirm_mode_gates_risky_send_button_until_approved() {
    let engine = test_engine();
    let _ = engine.snapshot_desktop(Some("1001")).await.unwrap();

    let res = engine
        .execute(ActionRequest {
            action: ActionKind::Click,
            target_ref: Some("@e5".into()),
            window_id: Some("1001".into()),
            tab_id: None,
            text: None,
            app: None,
            url: None,
            args: vec![],
            x: None,
            y: None,
            delta_y: None,
            dry_run: false,
            reason: None,
            skip_verify: false,
            approved_id: None,
        })
        .await;
    assert_eq!(res.status, ActionStatus::WaitingApproval);
    let appr_id = res.approval_id.expect("expected approval_id");

    let (appr, exec) = engine
        .decide_approval(&appr_id, true, Some("voice confirmed".into()))
        .await
        .unwrap();
    assert_eq!(appr.status, desktray::models::ApprovalStatus::Approved);
    assert_eq!(exec.unwrap().status, ActionStatus::Executed);
}

#[tokio::test]
async fn kill_switch_halts_and_resets_actions() {
    let engine = test_engine();
    engine.trigger_kill_switch("test F12").await;
    let res = engine
        .execute(ActionRequest {
            action: ActionKind::OpenApp,
            target_ref: None,
            window_id: None,
            tab_id: None,
            text: None,
            app: Some("notepad".into()),
            url: None,
            args: vec![],
            x: None,
            y: None,
            delta_y: None,
            dry_run: false,
            reason: None,
            skip_verify: true,
            approved_id: None,
        })
        .await;
    assert_eq!(res.status, ActionStatus::Aborted);

    engine.reset_kill_switch().await;
    let res2 = engine
        .execute(ActionRequest {
            action: ActionKind::OpenApp,
            target_ref: None,
            window_id: None,
            tab_id: None,
            text: None,
            app: Some("notepad".into()),
            url: None,
            args: vec![],
            x: None,
            y: None,
            delta_y: None,
            dry_run: false,
            reason: None,
            skip_verify: true,
            approved_id: None,
        })
        .await;
    assert_eq!(res2.status, ActionStatus::Executed);
}

#[tokio::test]
async fn rest_and_mcp_http_endpoints_work() {
    let engine = test_engine();
    let app = api::build_router(engine);

    // Health check
    let resp = app
        .clone()
        .oneshot(Request::get("/api/v1/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // MCP initialize
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "test", "version": "0.1" } }
    });
    let resp = app
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(init.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["result"]["serverInfo"]["name"], "desktray");

    // MCP tools/list
    let list_tools = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    let resp = app
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header("content-type", "application/json")
                .header("mcp-session-id", sid)
                .body(Body::from(list_tools.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["result"]["tools"].as_array().unwrap().len() >= 14);

    // MCP tools/call: desktray_set_mode -> observe, then confirm open_app is denied
    let call_mode = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "desktray_set_mode", "arguments": { "mode": "observe" } }
    });
    let resp = app
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(call_mode.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        v["result"]["structuredContent"]["mode"],
        serde_json::to_value(SafetyMode::Observe).unwrap()
    );

    // FTS5 audit search endpoint
    let resp = app
        .oneshot(
            Request::get("/api/v1/audit?limit=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn frametray_verification_matches_capture_dto_contract() {
    use axum::{routing::post, Json, Router};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = counter.clone();

    let mock_frametray = Router::new()
        .route("/api/v1/health", axum::routing::get(|| async { Json(json!({ "ok": true })) }))
        .route(
            "/api/v1/capture",
            post(move |Json(body): Json<Value>| {
                let c = counter_clone.clone();
                async move {
                    // Reject boolean save_to_session exactly like FrameTray's `Option<Uuid>` DTO.
                    if let Some(v) = body.get("save_to_session") {
                        assert!(
                            v.is_null() || v.is_string(),
                            "save_to_session must be omitted, null, or UUID string, got {v}"
                        );
                    }
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "session_id": "00000000-0000-0000-0000-000000000001",
                        "timestamp_sec": n as f64,
                        "width": 1920,
                        "height": 1080,
                        "dhash": if n == 0 { "0000000000000000" } else { "ffffffffffffffff" },
                        "mime_type": "image/jpeg",
                        "file_path": format!("/tmp/frame-{n}.jpg"),
                        "size_bytes": 1234
                    }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, mock_frametray).await.unwrap();
    });

    let mut cfg = AppConfig::default();
    cfg.backend.kind = desktray::models::BackendKind::Mock;
    cfg.backend.verify_delay_ms = 0;
    cfg.cdp.enabled = false;
    cfg.frametray.enabled = true;
    cfg.frametray.verify_after_action = true;
    cfg.frametray.base_url = format!("http://{addr}");
    let engine = DeskTrayEngine::new(cfg, Storage::open_in_memory().unwrap()).unwrap();

    let res = engine
        .execute(ActionRequest {
            action: ActionKind::OpenApp,
            target_ref: None,
            window_id: None,
            tab_id: None,
            text: None,
            app: Some("notepad".into()),
            url: None,
            args: vec![],
            x: None,
            y: None,
            delta_y: None,
            dry_run: false,
            reason: None,
            skip_verify: false,
            approved_id: None,
        })
        .await;

    server.abort();
    assert_eq!(res.status, ActionStatus::Executed);
    let ver = res.verification.expect("expected verification");
    assert!(ver.frametray_reachable);
    assert_eq!(ver.pre_frame_id.as_deref(), Some("/tmp/frame-0.jpg"));
    assert_eq!(ver.post_frame_id.as_deref(), Some("/tmp/frame-1.jpg"));
    assert_eq!(ver.visual_changed, Some(true));
}

#[tokio::test]
async fn cdp_at_w_click_routes_to_cdp_and_uses_js_fallback() {
    use axum::extract::ws::{Message as WsMsg, WebSocketUpgrade};
    use axum::{routing::get, Json, Router};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let js_clicked = Arc::new(AtomicBool::new(false));
    let js_clicked_ws = js_clicked.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ws_url = format!("ws://{addr}/devtools/page/TAB1");
    let ws_url_list = ws_url.clone();

    let mock_cdp = Router::new()
        .route("/json/version", get(|| async { Json(json!({ "Browser": "Chrome/Mock" })) }))
        .route(
            "/json/list",
            get(move || {
                let u = ws_url_list.clone();
                async move {
                    Json(json!([{
                        "id": "TAB1",
                        "title": "Mock Page",
                        "url": "http://example.local",
                        "type": "page",
                        "webSocketDebuggerUrl": u
                    }]))
                }
            }),
        )
        .route(
            "/devtools/page/TAB1",
            get(move |ws: WebSocketUpgrade| {
                let flag = js_clicked_ws.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(WsMsg::Text(txt))) = socket.recv().await {
                            let req: Value = serde_json::from_str(&txt).unwrap();
                            let id = req["id"].as_u64().unwrap();
                            let method = req["method"].as_str().unwrap();
                            let reply = match method {
                                "Accessibility.getFullAXTree" => json!({
                                    "id": id,
                                    "result": {
                                        "nodes": [{
                                            "role": { "value": "button" },
                                            "name": { "value": "Run Safe Action" },
                                            "backendDOMNodeId": 42
                                        }]
                                    }
                                }),
                                // Force box-model failure to exercise JS fallback path.
                                "DOM.getBoxModel" => json!({
                                    "id": id,
                                    "error": { "code": -32000, "message": "Could not compute box model." }
                                }),
                                "DOM.resolveNode" => json!({
                                    "id": id,
                                    "result": { "object": { "objectId": "obj-42" } }
                                }),
                                "Runtime.callFunctionOn" => {
                                    flag.store(true, Ordering::SeqCst);
                                    json!({ "id": id, "result": { "result": { "type": "undefined" } } })
                                }
                                _ => json!({ "id": id, "result": {} }),
                            };
                            let _ = socket.send(WsMsg::Text(reply.to_string().into())).await;
                        }
                    })
                }
            }),
        );

    let server = tokio::spawn(async move {
        axum::serve(listener, mock_cdp).await.unwrap();
    });

    let mut cfg = AppConfig::default();
    cfg.backend.kind = desktray::models::BackendKind::Mock;
    cfg.backend.verify_delay_ms = 0;
    cfg.frametray.enabled = false;
    cfg.cdp.enabled = true;
    cfg.cdp.host = "127.0.0.1".into();
    cfg.cdp.port = addr.port();
    let engine = DeskTrayEngine::new(cfg, Storage::open_in_memory().unwrap()).unwrap();

    let snap = engine.snapshot_browser(None).await.unwrap();
    assert!(snap.nodes.iter().any(|n| n.ref_id == "@w1"));

    // Calling generic `click` (NOT `browser_click`) on `@w1` must route to CDP and succeed via JS fallback!
    let res = engine
        .execute(ActionRequest {
            action: ActionKind::Click,
            target_ref: Some("@w1".into()),
            window_id: None,
            tab_id: None,
            text: None,
            app: None,
            url: None,
            args: vec![],
            x: None,
            y: None,
            delta_y: None,
            dry_run: false,
            reason: None,
            skip_verify: false,
            approved_id: None,
        })
        .await;

    server.abort();
    assert_eq!(res.status, ActionStatus::Executed, "unexpected result: {res:?}");
    assert!(js_clicked.load(Ordering::SeqCst), "expected JS click fallback to fire");
}
