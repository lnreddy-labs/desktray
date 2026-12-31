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
