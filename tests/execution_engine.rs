use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tower::ServiceExt;

use desktray::api;
use desktray::config::AppConfig;
use desktray::models::{
    ActionKind, ActionRequest, ActionStatus, AxNode, BackendKind, ElementSelector, ExecutionTier,
    Rect, RefScope, SafetyMode, VisualPolicy, WindowInfo,
};
use desktray::plan::{ExecutionPlan, PlanStatus, PlanStep, StepCondition};
use desktray::platform::mock::MockBackend;
use desktray::platform::DesktopBackend;
use desktray::verify::Postcondition;
use desktray::{DeskTrayEngine, Storage};

fn engine_with_mock(mode: SafetyMode) -> (DeskTrayEngine, Arc<MockBackend>) {
    let mut cfg = AppConfig::default();
    cfg.backend.kind = BackendKind::Mock;
    cfg.backend.verify_delay_ms = 0;
    cfg.policy.mode = mode;
    cfg.frametray.enabled = false;
    cfg.cdp.enabled = false;
    let mock = Arc::new(MockBackend::new());
    let engine =
        DeskTrayEngine::with_backend(cfg, Storage::open_in_memory().unwrap(), mock.clone()).unwrap();
    (engine, mock)
}

#[tokio::test]
async fn multi_action_notepad_plan_executes_locally_with_zero_screenshots() {
    let (engine, _mock) = engine_with_mock(SafetyMode::Confirm);

    let plan: ExecutionPlan = serde_json::from_value(json!({
        "plan_id": "notepad-e2e",
        "session_id": "sess-notepad",
        "application": "notepad",
        "visual_policy": "on_failure",
        "actions": [
            {
                "id": "step-1",
                "type": "ensure_application_open",
                "postconditions": [
                    { "type": "window_exists", "app_or_title": "notepad" }
                ]
            },
            {
                "id": "step-2",
                "type": "read_active_document",
                "depends_on": ["step-1"],
                "save_output_as": "existing_doc"
            },
            {
                "id": "step-3",
                "action": "press_keys",
                "text": "ctrl+t",
                "depends_on": ["step-2"]
            },
            {
                "id": "step-4",
                "type": "write_text",
                "text": "Hello Jarvis",
                "depends_on": ["step-3"],
                "postconditions": [
                    { "type": "document_contains", "expected": "Hello Jarvis" }
                ]
            }
        ]
    }))
    .unwrap();

    let report = engine.execute_plan(plan).await;
    assert_eq!(report.status, PlanStatus::Completed, "report: {report:?}");
    assert_eq!(report.succeeded_steps, 4);
    assert_eq!(report.failed_steps, 0);
    assert_eq!(report.screenshot_count, 0);
    assert!(!report.needs_agent_reasoning);
    assert!(report.outputs.contains_key("existing_doc"));
    let doc_content = report.outputs["existing_doc"]["content"].as_str().unwrap();
    assert!(doc_content.contains("Existing Notepad document content"));

    // Verify diagnostics endpoint retains this execution trace.
    let diag = engine.get_diagnostics(Some(&report.execution_id), 1).await;
    assert_eq!(diag["execution"]["execution_id"], report.execution_id);
}

#[tokio::test]
async fn batch_plan_cannot_bypass_blocked_apps_or_confirm_approvals() {
    let (engine, mock) = engine_with_mock(SafetyMode::Confirm);

    // 1. Blocked executable in step 2 must reject the ENTIRE plan before step 1 runs.
    let blocked_plan = ExecutionPlan {
        plan_id: Some("blocked-test".into()),
        session_id: Some("s-sec".into()),
        application: None,
        window_id: None,
        tab_id: None,
        actions: vec![
            {
                let mut s = PlanStep::simple("s1", ActionKind::OpenApp);
                s.app = Some("notepad".into());
                s
            },
            {
                let mut s = PlanStep::simple("s2", ActionKind::EnsureAppOpen);
                s.app = Some("regedit.exe".into());
                s
            },
        ],
        stop_on_failure: true,
        timeout_ms: None,
        visual_policy: Some(VisualPolicy::Never),
        guard_foreground: Some(true),
        dry_run: false,
        approved_id: None,
        initial_vars: HashMap::new(),
    };
    let rep = engine.execute_plan(blocked_plan).await;
    assert_eq!(rep.status, PlanStatus::Denied);
    assert!(mock.launched_apps().is_empty(), "step 1 must not run when step 2 is denied");

    // 2. Risky step (close_window) in confirm mode must pause the entire plan for approval.
    let risky_plan = ExecutionPlan {
        plan_id: Some("risky-test".into()),
        session_id: Some("s-sec".into()),
        application: None,
        window_id: Some("1001".into()),
        tab_id: None,
        actions: vec![
            {
                let mut s = PlanStep::simple("s1", ActionKind::OpenApp);
                s.app = Some("notepad".into());
                s
            },
            PlanStep::simple("s2", ActionKind::CloseWindow),
        ],
        stop_on_failure: true,
        timeout_ms: None,
        visual_policy: Some(VisualPolicy::Never),
        guard_foreground: Some(true),
        dry_run: false,
        approved_id: None,
        initial_vars: HashMap::new(),
    };
    let rep2 = engine.execute_plan(risky_plan).await;
    assert_eq!(rep2.status, PlanStatus::WaitingApproval);
    assert_eq!(rep2.approval_ids.len(), 1);
    assert!(mock.launched_apps().is_empty(), "batch must not execute before risky step approval");
}

#[tokio::test]
async fn conditional_branching_and_variable_interpolation_work_locally() {
    let (engine, _mock) = engine_with_mock(SafetyMode::Execute);

    let mut s1 = PlanStep::simple("open", ActionKind::EnsureAppOpen);
    s1.app = Some("notepad".into());

    let mut s2 = PlanStep::simple("read", ActionKind::ReadContent);
    s2.depends_on = vec!["open".into()];
    s2.save_output_as = Some("initial".into());

    let mut s3 = PlanStep::simple("conditional_write", ActionKind::TypeText);
    s3.depends_on = vec!["read".into()];
    s3.condition = Some(StepCondition::IfVarContains {
        var: "initial".into(),
        substring: "Existing".into(),
    });
    s3.text = Some(" — appended by {{agent}}".into());
    s3.postconditions = vec![Postcondition::DocumentContains {
        expected: "appended by DeskTray".into(),
        window_id: None,
    }];

    let mut s4 = PlanStep::simple("skipped_branch", ActionKind::TypeText);
    s4.condition = Some(StepCondition::IfVarEquals {
        var: "agent".into(),
        value: "OtherAgent".into(),
    });
    s4.text = Some("SHOULD NOT APPEAR".into());

    let mut vars = HashMap::new();
    vars.insert("agent".into(), "DeskTray".into());

    let plan = ExecutionPlan {
        plan_id: Some("cond-plan".into()),
        session_id: Some("s-cond".into()),
        application: Some("notepad".into()),
        window_id: None,
        tab_id: None,
        actions: vec![s1, s2, s3, s4],
        stop_on_failure: true,
        timeout_ms: None,
        visual_policy: Some(VisualPolicy::Never),
        guard_foreground: Some(true),
        dry_run: false,
        approved_id: None,
        initial_vars: vars,
    };

    let rep = engine.execute_plan(plan).await;
    assert_eq!(rep.status, PlanStatus::Completed, "report: {rep:?}");
    assert_eq!(rep.succeeded_steps, 3);
    assert_eq!(rep.skipped_steps, 1);
    let content = engine
        .read_content(None, None, None, None, Some("s-cond"))
        .await
        .unwrap();
    let txt = content["content"].as_str().unwrap();
    assert!(txt.contains("appended by DeskTray"));
    assert!(!txt.contains("SHOULD NOT APPEAR"));
}

#[tokio::test]
async fn foreground_drift_guard_recovers_unexpected_window_focus_locally() {
    let (engine, mock) = engine_with_mock(SafetyMode::Execute);

    // Open Notepad, then deliberately steal focus back to Outlook (1001).
    let mut open_req = ActionRequest::simple(ActionKind::OpenApp);
    open_req.app = Some("notepad".into());
    open_req.skip_verify = true;
    engine.execute(open_req).await;
    mock.focus_window("1001").await.unwrap();

    // Run a plan targeting Notepad: foreground guard should detect Outlook is focused and refocus Notepad.
    let mut step = PlanStep::simple("write", ActionKind::TypeText);
    step.text = Some("Recovered text".into());
    step.postconditions = vec![Postcondition::DocumentContains {
        expected: "Recovered text".into(),
        window_id: None,
    }];

    let plan = ExecutionPlan {
        plan_id: Some("fg-recovery".into()),
        session_id: Some("s-rec".into()),
        application: Some("notepad".into()),
        window_id: None,
        tab_id: None,
        actions: vec![step],
        stop_on_failure: true,
        timeout_ms: None,
        visual_policy: Some(VisualPolicy::Never),
        guard_foreground: Some(true),
        dry_run: false,
        approved_id: None,
        initial_vars: HashMap::new(),
    };

    let rep = engine.execute_plan(plan).await;
    assert_eq!(rep.status, PlanStatus::Completed, "report: {rep:?}");
    assert!(rep.recovery_attempts >= 1, "expected deterministic foreground recovery");
    assert!(!rep.steps[0].recovery_actions.is_empty());
}

#[tokio::test]
async fn persistent_refs_reacquire_after_invalidation_and_detect_closed_window() {
    let (engine, mock) = engine_with_mock(SafetyMode::Execute);

    // Snapshot Outlook (1001) and Chrome (1002) in the same session.
    let _ = engine
        .snapshot_desktop_scoped(desktray::models::SnapshotRequest {
            window_id: Some("1001".into()),
            session_id: Some("s-persist".into()),
            force_refresh: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let _ = engine
        .snapshot_desktop_scoped(desktray::models::SnapshotRequest {
            window_id: Some("1002".into()),
            session_id: Some("s-persist".into()),
            force_refresh: true,
            ..Default::default()
        })
        .await
        .unwrap();

    // Mark window 1001 stale via refresh_context (simulating UIA StructureChanged).
    let _ = engine
        .refresh_context(Some("s-persist"), Some("1001"), false)
        .await;

    // Acting on @e2 in window 1001 must transparently reacquire and succeed!
    let mut req = ActionRequest::simple(ActionKind::SetValue);
    req.session_id = Some("s-persist".into());
    req.window_id = Some("1001".into());
    req.target_ref = Some("@e2".into());
    req.text = Some("reacquired@example.com".into());
    req.skip_verify = true;
    let res = engine.execute(req).await;
    assert_eq!(res.status, ActionStatus::Executed, "res: {res:?}");
    assert_eq!(
        res.strategy.as_ref().map(|s| s.tier),
        Some(ExecutionTier::NativeSemantic)
    );

    // Closing window 1001 must prevent acting on its stale ref.
    mock.close_window("1001").await.unwrap();
    let _ = engine
        .refresh_context(Some("s-persist"), Some("1001"), false)
        .await;
    let mut req2 = ActionRequest::simple(ActionKind::Click);
    req2.session_id = Some("s-persist".into());
    req2.window_id = Some("1001".into());
    req2.target_ref = Some("@e2".into());
    req2.skip_verify = true;
    let res2 = engine.execute(req2).await;
    assert_eq!(res2.status, ActionStatus::Failed);
}

#[tokio::test]
async fn low_accessibility_app_triggers_visual_fallback_recommendation() {
    let (engine, mock) = engine_with_mock(SafetyMode::Execute);

    // Add a custom-rendered window whose sole control exposes neither UIA patterns nor bounds.
    mock.add_window(
        WindowInfo {
            id: "2099".into(),
            title: "Custom OpenGL App".into(),
            process_name: "custom_canvas.exe".into(),
            pid: 9999,
            class_name: "OpenGLHost".into(),
            is_foreground: true,
            is_minimized: false,
            bounds: Rect { x: 0, y: 0, width: 1024, height: 768 },
        },
        vec![AxNode {
            ref_id: "@e1".into(),
            scope: RefScope::Desktop,
            role: "Pane".into(),
            name: "CanvasSurface".into(),
            value: None,
            automation_id: None,
            enabled: true,
            focused: true,
            interactive: false,
            depth: 0,
            bounds: None,
            backend_id: Some("gl-1".into()),
            class_name: Some("OpenGLCanvas".into()),
            is_offscreen: Some(false),
            pid: Some(9999),
            window_id: Some("2099".into()),
            supported_patterns: vec![],
            is_toggled: None,
            is_expanded: None,
            is_selected: None,
        }],
    );

    let _ = engine.snapshot_desktop(Some("2099")).await.unwrap();
    let mut step = PlanStep::simple("click_canvas", ActionKind::Click);
    step.target_ref = Some("@e1".into());
    step.window_id = Some("2099".into());

    let plan = ExecutionPlan {
        plan_id: Some("tier3-test".into()),
        session_id: None,
        application: None,
        window_id: Some("2099".into()),
        tab_id: None,
        actions: vec![step],
        stop_on_failure: true,
        timeout_ms: None,
        visual_policy: Some(VisualPolicy::Never),
        guard_foreground: Some(false),
        dry_run: false,
        approved_id: None,
        initial_vars: HashMap::new(),
    };

    let rep = engine.execute_plan(plan).await;
    assert!(rep.needs_agent_reasoning);
    assert_eq!(
        rep.steps[0].strategy.as_ref().map(|s| s.tier),
        Some(ExecutionTier::VisualFallback)
    );
}

#[tokio::test]
async fn visual_policy_controls_optional_frametray_captures_strictly() {
    use axum::{routing::post, Json, Router};

    let captures = Arc::new(AtomicUsize::new(0));
    let cap_clone = captures.clone();

    let mock_ft = Router::new()
        .route("/api/v1/health", axum::routing::get(|| async { Json(json!({ "ok": true })) }))
        .route(
            "/api/v1/capture",
            post(move || {
                let c = cap_clone.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "file_path": format!("/tmp/ft-{n}.jpg"),
                        "dhash": format!("{n:016x}")
                    }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        axum::serve(listener, mock_ft).await.unwrap();
    });

    let mut cfg = AppConfig::default();
    cfg.backend.kind = BackendKind::Mock;
    cfg.backend.verify_delay_ms = 0;
    cfg.policy.mode = SafetyMode::Execute;
    cfg.cdp.enabled = false;
    cfg.frametray.enabled = true;
    cfg.frametray.base_url = format!("http://{addr}");
    cfg.frametray.visual_policy = VisualPolicy::Checkpoints;

    let engine = DeskTrayEngine::new(cfg, Storage::open_in_memory().unwrap()).unwrap();

    // 3-step plan with ONLY step-3 marked visual_checkpoint=true -> exactly 1 capture (NOT 6!).
    let mut s1 = PlanStep::simple("s1", ActionKind::EnsureAppOpen);
    s1.app = Some("notepad".into());
    let mut s2 = PlanStep::simple("s2", ActionKind::TypeText);
    s2.text = Some("Checkpoint test".into());
    let mut s3 = PlanStep::simple("s3", ActionKind::ReadContent);
    s3.visual_checkpoint = true;

    let plan = ExecutionPlan {
        plan_id: Some("vp-test".into()),
        session_id: None,
        application: Some("notepad".into()),
        window_id: None,
        tab_id: None,
        actions: vec![s1, s2, s3],
        stop_on_failure: true,
        timeout_ms: None,
        visual_policy: Some(VisualPolicy::Checkpoints),
        guard_foreground: Some(true),
        dry_run: false,
        approved_id: None,
        initial_vars: HashMap::new(),
    };

    let rep = engine.execute_plan(plan).await;
    srv.abort();
    assert_eq!(rep.status, PlanStatus::Completed);
    assert_eq!(rep.screenshot_count, 1);
    assert_eq!(captures.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cdp_multi_tab_plan_closes_other_tabs_navigates_and_verifies_url_in_one_batch() {
    use axum::extract::{
        ws::{Message as WsMsg, WebSocketUpgrade},
        Path,
    };
    use axum::{routing::get, Json, Router};

    #[derive(Clone)]
    struct TabState {
        id: String,
        title: String,
        url: String,
    }

    let tabs = Arc::new(Mutex::new(vec![
        TabState { id: "T1".into(), title: "First".into(), url: "https://example.com".into() },
        TabState { id: "T2".into(), title: "Second".into(), url: "https://news.ycombinator.com".into() },
        TabState { id: "T3".into(), title: "Third".into(), url: "https://rust-lang.org".into() },
    ]));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let tabs_list = tabs.clone();
    let tabs_close = tabs.clone();
    let tabs_ws = tabs.clone();

    let mock_cdp = Router::new()
        .route("/json/version", get(|| async { Json(json!({ "Browser": "Chrome/Mock" })) }))
        .route(
            "/json/list",
            get(move || {
                let ts = tabs_list.clone();
                async move {
                    let list: Vec<Value> = ts
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|t| {
                            json!({
                                "id": t.id,
                                "title": t.title,
                                "url": t.url,
                                "type": "page",
                                "webSocketDebuggerUrl": format!("ws://{addr}/devtools/page/{}", t.id)
                            })
                        })
                        .collect();
                    Json(list)
                }
            }),
        )
        .route(
            "/json/close/{id}",
            get(move |Path(id): Path<String>| {
                let ts = tabs_close.clone();
                async move {
                    ts.lock().unwrap().retain(|t| t.id != id);
                    "Target is closing"
                }
            }),
        )
        .route("/json/activate/{id}", get(|| async { "Target activated" }))
        .route(
            "/devtools/page/{id}",
            get(move |Path(tid): Path<String>, ws: WebSocketUpgrade| {
                let ts = tabs_ws.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(WsMsg::Text(txt))) = socket.recv().await {
                            let req: Value = serde_json::from_str(&txt).unwrap();
                            let id = req["id"].as_u64().unwrap();
                            let method = req["method"].as_str().unwrap();
                            let reply = match method {
                                "Page.navigate" => {
                                    let new_url = req["params"]["url"].as_str().unwrap().to_string();
                                    if let Some(t) = ts.lock().unwrap().iter_mut().find(|t| t.id == tid) {
                                        t.url = new_url;
                                        t.title = "GitHub".into();
                                    }
                                    json!({ "id": id, "result": { "frameId": "F1" } })
                                }
                                "Runtime.evaluate" => {
                                    let cur = ts.lock().unwrap().iter().find(|t| t.id == tid).cloned();
                                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                                    if expr.contains("readyState") {
                                        let (u, title) = cur
                                            .map(|c| (c.url, c.title))
                                            .unwrap_or_default();
                                        json!({
                                            "id": id,
                                            "result": {
                                                "result": {
                                                    "value": { "url": u, "title": title, "readyState": "complete" }
                                                }
                                            }
                                        })
                                    } else {
                                        json!({
                                            "id": id,
                                            "result": { "result": { "value": "GitHub: Let's build from here" } }
                                        })
                                    }
                                }
                                _ => json!({ "id": id, "result": {} }),
                            };
                            let _ = socket.send(WsMsg::Text(reply.to_string().into())).await;
                        }
                    })
                }
            }),
        );

    let srv = tokio::spawn(async move {
        axum::serve(listener, mock_cdp).await.unwrap();
    });

    let mut cfg = AppConfig::default();
    cfg.backend.kind = BackendKind::Mock;
    cfg.backend.verify_delay_ms = 0;
    cfg.policy.mode = SafetyMode::Execute;
    cfg.frametray.enabled = false;
    cfg.cdp.enabled = true;
    cfg.cdp.host = "127.0.0.1".into();
    cfg.cdp.port = addr.port();
    let engine = DeskTrayEngine::new(cfg, Storage::open_in_memory().unwrap()).unwrap();

    let plan: ExecutionPlan = serde_json::from_value(json!({
        "plan_id": "chrome-github-bookmark",
        "session_id": "sess-chrome",
        "actions": [
            {
                "id": "close-others",
                "action": "browser_close_other_tabs",
                "postconditions": [
                    { "type": "browser_tab_count", "exact": 1 }
                ]
            },
            {
                "id": "nav-github",
                "action": "browser_navigate",
                "url": "https://github.com",
                "depends_on": ["close-others"],
                "postconditions": [
                    { "type": "browser_url_contains", "substring": "github.com" }
                ]
            },
            {
                "id": "bookmark",
                "action": "browser_bookmark",
                "depends_on": ["nav-github"],
                "save_output_as": "bookmark_info"
            }
        ]
    }))
    .unwrap();

    let rep = engine.execute_plan(plan).await;
    srv.abort();
    assert_eq!(rep.status, PlanStatus::Completed, "report: {rep:?}");
    assert_eq!(rep.succeeded_steps, 3);
    assert_eq!(rep.screenshot_count, 0);
}

#[tokio::test]
async fn new_composable_mcp_tools_and_rest_endpoints_work_end_to_end() {
    let (engine, _mock) = engine_with_mock(SafetyMode::Execute);
    let app = api::build_router(engine);

    // Verify tools/list exposes all 22 tools (14 v0.1 + 8 new composable tools).
    let list_req = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let resp = app
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(list_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    let tools = v["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 22);

    // Call desktray_inspect via MCP (concise capabilities, no verbose UI tree by default).
    let inspect_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "desktray_inspect", "arguments": { "window_id": "1001" } }
    });
    let resp = app
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(inspect_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["result"]["structuredContent"]["capabilities"]["process_name"], "olk.exe");
    assert!(v["result"]["structuredContent"].get("snapshot").is_none());

    // Call desktray_query_ui via MCP (targeted search without full tree).
    let query_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "desktray_query_ui",
            "arguments": { "window_id": "1001", "role": "Edit", "name": "Subject" }
        }
    });
    let resp = app
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(query_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["result"]["structuredContent"]["count"], 1);

    // Call desktray_verify via MCP.
    let verify_req = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "desktray_verify",
            "arguments": {
                "checks": [
                    { "type": "window_exists", "app_or_title": "outlook" },
                    { "type": "control_exists", "role": "Button", "name": "Send", "window_id": "1001" }
                ]
            }
        }
    });
    let resp = app
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(verify_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["result"]["structuredContent"]["all_passed"], true);

    // Call REST /api/v1/plans/execute directly.
    let rest_plan = json!({
        "plan_id": "rest-smoke",
        "actions": [
            { "id": "s1", "action": "ensure_app_open", "app": "explorer" },
            {
                "id": "s2",
                "action": "double_click",
                "selector": { "role": "ListItem", "name": "notes.txt" },
                "depends_on": ["s1"]
            }
        ]
    });
    let resp = app
        .oneshot(
            Request::post("/api/v1/plans/execute")
                .header("content-type", "application/json")
                .body(Body::from(rest_plan.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["status"], "completed");
}

#[tokio::test]
async fn selector_direct_act_works_without_prior_full_snapshot() {
    let (engine, _mock) = engine_with_mock(SafetyMode::Execute);
    let mut req = ActionRequest::simple(ActionKind::SetValue);
    req.window_id = Some("1001".into());
    req.selector = Some(ElementSelector {
        automation_id: Some("mail_subject".into()),
        ..Default::default()
    });
    req.text = Some("Direct selector subject".into());
    req.skip_verify = true;

    let res = engine.execute(req).await;
    assert_eq!(res.status, ActionStatus::Executed);

    let verify = engine
        .verify_postconditions(
            vec![Postcondition::ControlValueEquals {
                selector: ElementSelector {
                    automation_id: Some("mail_subject".into()),
                    ..Default::default()
                },
                expected: "Direct selector subject".into(),
                window_id: Some("1001".into()),
            }],
            Some("1001"),
            None,
        )
        .await;
    assert!(verify.all_passed);
}
