use anyhow::{anyhow, Result};
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cdp::CdpClient;
use crate::config::AppConfig;
use crate::events::EventBus;
use crate::frametray::FrameTrayClient;
use crate::models::{
    ActionKind, ActionRequest, ActionResult, ActionRiskLevel, ActionStatus,
    ApplicationCapabilities, ApprovalRecord, ApprovalStatus, AuditRecord, AxNode, AxSnapshot,
    BrowserTab, DaemonActivity, DaemonEvent, DaemonStatus, ElementSelector, ExecutionTier,
    RefScope, SafetyMode, SnapshotMode, SnapshotRequest, StrategyRecord, VerificationInfo,
    VisualPolicy, WebhookRecord, WindowInfo,
};
use crate::plan::{
    interpolate_postcondition, validate_plan, ExecutionPlan, PlanExecutionReport, PlanStatus,
    PlanStep, StepCondition, StepExecutionResult, StepFailurePolicy, TraceEntry,
};
use crate::platform::{create_backend, DesktopBackend};
use crate::policy::{normalize_app_name, PolicyDecision, PolicyEngine};
use crate::session::{RefLookup, SessionManager, UiChangeEvent, DEFAULT_SESSION_ID};
use crate::storage::Storage;
use crate::strategy::{execute_adaptive, StrategyOutcome};
use crate::verify::{
    capture_checkpoint, evaluate_postconditions, restore_checkpoint, Postcondition,
    RecoveryCheckpoint, VerificationReport,
};

struct EngineInner {
    policy: PolicyEngine,
    activity: DaemonActivity,
    halted: bool,
    sessions: SessionManager,
    active_cancel: Option<CancellationToken>,
    active_executions: HashMap<String, CancellationToken>,
    recent_executions: VecDeque<PlanExecutionReport>,
}

/// Core DeskTray orchestration engine tying together:
/// - `DesktopBackend` (cached UIA3 with semantic patterns on Windows, or rich stateful Mock)
/// - `CdpClient` (pooled raw Chrome DevTools Protocol WebSocket sessions)
/// - `SessionManager` (session-scoped persistent `@e`/`@w` refs + event-driven cache invalidation)
/// - `PlanExecutor` (multi-action batch plans with dependencies, conditionals, local verification & recovery)
/// - `FrameTrayClient` (strictly optional visual companion governed by `VisualPolicy`)
/// - `PolicyEngine` (`Observe` / `Confirm` / `Execute` + hard blocklists + plan pre-validation)
/// - `Storage` (SQLite WAL + FTS5 audit log, approvals, HMAC webhooks)
/// - `EventBus` (SSE, WebSocket, webhooks, MCP subscriptions, system tray)
#[derive(Clone)]
pub struct DeskTrayEngine {
    cfg: Arc<AppConfig>,
    backend: Arc<dyn DesktopBackend>,
    cdp: CdpClient,
    frametray: FrameTrayClient,
    storage: Storage,
    events: EventBus,
    inner: Arc<RwLock<EngineInner>>,
    act_lock: Arc<Mutex<()>>,
    started_at: Instant,
}

impl DeskTrayEngine {
    pub fn new(cfg: AppConfig, storage: Storage) -> Result<Self> {
        let backend = create_backend(&cfg.backend)?;
        Self::with_backend(cfg, storage, Arc::from(backend))
    }

    pub fn with_backend(
        cfg: AppConfig,
        storage: Storage,
        backend: Arc<dyn DesktopBackend>,
    ) -> Result<Self> {
        let cdp = CdpClient::new(cfg.cdp.clone());
        let frametray = FrameTrayClient::new(cfg.frametray.clone());
        let events = EventBus::new(256);
        let policy = PolicyEngine::new(cfg.policy.clone());
        let sessions = SessionManager::new(
            cfg.backend.ref_ttl_secs,
            cfg.backend.snapshot_cache_ttl_ms,
        );

        let inner = Arc::new(RwLock::new(EngineInner {
            policy,
            activity: DaemonActivity::Idle,
            halted: false,
            sessions,
            active_cancel: None,
            active_executions: HashMap::new(),
            recent_executions: VecDeque::new(),
        }));

        // Subscribe to OS UI automation events for event-driven cache invalidation.
        if let Some(mut ui_rx) = backend.subscribe_ui_events() {
            if tokio::runtime::Handle::try_current().is_ok() {
                let inner_ev = inner.clone();
                tokio::spawn(async move {
                    loop {
                        match ui_rx.recv().await {
                            Ok(ev) => {
                                inner_ev.write().await.sessions.handle_ui_event(ev);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                inner_ev
                                    .write()
                                    .await
                                    .sessions
                                    .handle_ui_event(UiChangeEvent::StructureChanged {
                                        window_id: None,
                                    });
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
            }
        }

        Ok(Self {
            cfg: Arc::new(cfg),
            backend,
            cdp,
            frametray,
            storage,
            events,
            inner,
            act_lock: Arc::new(Mutex::new(())),
            started_at: Instant::now(),
        })
    }

    pub fn config(&self) -> &AppConfig {
        &self.cfg
    }

    pub fn events(&self) -> &EventBus {
        &self.events
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    pub fn backend(&self) -> &Arc<dyn DesktopBackend> {
        &self.backend
    }

    pub fn uia_call_count(&self) -> u64 {
        self.backend.uia_call_count()
    }

    pub async fn status(&self) -> DaemonStatus {
        let _ = self.storage.expire_stale_approvals();
        let pending_approvals = self.storage.count_pending_approvals().unwrap_or(0);
        let (
            activity,
            safety_mode,
            halted,
            desktop_refs,
            browser_refs,
            active_sessions,
            active_executions,
        ) = {
            let g = self.inner.read().await;
            (
                g.activity,
                g.policy.mode(),
                g.halted,
                g.sessions.total_desktop_refs(),
                g.sessions.total_browser_refs(),
                g.sessions.session_count(),
                g.active_executions.len(),
            )
        };
        let (cdp_reachable, frametray_reachable) =
            tokio::join!(self.cdp.is_reachable(), self.frametray.is_reachable());

        DaemonStatus {
            version: env!("CARGO_PKG_VERSION").to_string(),
            backend: self.backend.name().to_string(),
            activity,
            safety_mode,
            halted,
            pending_approvals,
            cached_desktop_refs: desktop_refs,
            cached_browser_refs: browser_refs,
            cdp_reachable,
            cdp_url: self.cdp.base_url(),
            frametray_reachable,
            frametray_url: self.frametray.base_url().to_string(),
            listen_url: self.cfg.base_url(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            active_sessions,
            active_executions,
            visual_policy: self.frametray.visual_policy(),
        }
    }

    pub async fn set_safety_mode(&self, mode: SafetyMode) -> SafetyMode {
        {
            let mut g = self.inner.write().await;
            g.policy.set_mode(mode);
        }
        self.events.publish(DaemonEvent::SafetyModeChanged {
            mode,
            at: Utc::now(),
        });
        mode
    }

    /// Trigger the global kill switch: cancel any in-flight action/plans and halt further mutations.
    pub async fn trigger_kill_switch(&self, reason: impl Into<String>) {
        let reason = reason.into();
        {
            let mut g = self.inner.write().await;
            g.halted = true;
            g.activity = DaemonActivity::Halted;
            if let Some(tok) = g.active_cancel.take() {
                tok.cancel();
            }
            for (_, tok) in g.active_executions.drain() {
                tok.cancel();
            }
        }
        self.events.publish(DaemonEvent::KillSwitchTriggered {
            reason,
            at: Utc::now(),
        });
        self.events.publish(DaemonEvent::ActivityChanged {
            activity: DaemonActivity::Halted,
            at: Utc::now(),
        });
    }

    /// Clear the halted state so actions can resume.
    pub async fn reset_kill_switch(&self) {
        {
            let mut g = self.inner.write().await;
            g.halted = false;
            g.activity = DaemonActivity::Idle;
        }
        self.events.publish(DaemonEvent::KillSwitchReset { at: Utc::now() });
        self.events.publish(DaemonEvent::ActivityChanged {
            activity: DaemonActivity::Idle,
            at: Utc::now(),
        });
    }

    /// Cancel a specific active plan execution (or all active executions if `execution_id` is None).
    pub async fn cancel_execution(
        &self,
        execution_id: Option<&str>,
        reason: Option<&str>,
    ) -> Value {
        let reason_str = reason.unwrap_or("cancelled by caller").to_string();
        let mut cancelled = Vec::new();
        {
            let mut g = self.inner.write().await;
            if let Some(eid) = execution_id {
                if let Some(tok) = g.active_executions.remove(eid) {
                    tok.cancel();
                    cancelled.push(eid.to_string());
                }
            } else {
                for (eid, tok) in g.active_executions.drain() {
                    tok.cancel();
                    cancelled.push(eid);
                }
            }
        }
        for eid in &cancelled {
            self.events.publish(DaemonEvent::PlanCancelled {
                execution_id: eid.clone(),
                reason: reason_str.clone(),
                at: Utc::now(),
            });
        }
        json!({
            "cancelled": cancelled,
            "count": cancelled.len(),
            "reason": reason_str,
        })
    }

    pub async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        self.backend.list_windows().await
    }

    /// Capture a desktop accessibility snapshot (uses session cache unless `force_refresh` is true).
    pub async fn snapshot_desktop(&self, window_id: Option<&str>) -> Result<AxSnapshot> {
        self.snapshot_desktop_scoped(SnapshotRequest {
            window_id: window_id.map(str::to_string),
            mode: SnapshotMode::Full,
            force_refresh: true,
            ..Default::default()
        })
        .await
    }

    /// Capture a full, subtree, focused, element, or incremental desktop snapshot.
    pub async fn snapshot_desktop_scoped(&self, req: SnapshotRequest) -> Result<AxSnapshot> {
        let sid = req.session_id.as_deref();
        if !req.force_refresh && matches!(req.mode, SnapshotMode::Full | SnapshotMode::Incremental)
        {
            let cached = self.inner.write().await.sessions.get_fresh_snapshot(
                sid,
                RefScope::Desktop,
                req.window_id.as_deref(),
            );
            if let Some(snap) = cached {
                return Ok(snap);
            }
        }

        let snap = self
            .backend
            .capture_snapshot(
                &req,
                self.cfg.backend.max_ax_nodes,
                self.cfg.backend.max_ax_depth,
            )
            .await?;

        // Record full snapshots into the session ref registry so `@eN` refs persist cleanly.
        if matches!(req.mode, SnapshotMode::Full | SnapshotMode::Incremental) {
            let win_info = self
                .backend
                .list_windows()
                .await
                .ok()
                .and_then(|wins| wins.into_iter().find(|w| w.id == snap.target_id));
            self.inner
                .write()
                .await
                .sessions
                .record_snapshot(sid, &snap, win_info.as_ref());
        }
        Ok(snap)
    }

    pub async fn list_browser_tabs(&self) -> Result<Vec<BrowserTab>> {
        self.cdp.list_tabs().await
    }

    pub async fn open_browser_tab(&self, url: &str) -> Result<BrowserTab> {
        let tab = self.cdp.open_tab(url).await?;
        self.inner
            .write()
            .await
            .sessions
            .handle_ui_event(UiChangeEvent::BrowserTabChanged {
                tab_id: Some(tab.id.clone()),
            });
        Ok(tab)
    }

    pub async fn snapshot_browser(&self, tab_id: Option<&str>) -> Result<AxSnapshot> {
        self.snapshot_browser_scoped(tab_id, None, true).await
    }

    pub async fn snapshot_browser_scoped(
        &self,
        tab_id: Option<&str>,
        session_id: Option<&str>,
        force_refresh: bool,
    ) -> Result<AxSnapshot> {
        if !force_refresh {
            let cached = self.inner.write().await.sessions.get_fresh_snapshot(
                session_id,
                RefScope::Browser,
                tab_id,
            );
            if let Some(snap) = cached {
                return Ok(snap);
            }
        }
        let snap = self
            .cdp
            .capture_ax_tree(tab_id, self.cfg.backend.max_ax_nodes)
            .await?;
        self.inner
            .write()
            .await
            .sessions
            .record_snapshot(session_id, &snap, None);
        Ok(snap)
    }

    /// Inspect an application/window: ownership, available automation mechanisms, supported patterns,
    /// and optional targeted snapshot (does NOT dump verbose full trees by default).
    pub async fn inspect_target(
        &self,
        window_id: Option<&str>,
        app: Option<&str>,
        session_id: Option<&str>,
        include_snapshot: bool,
        mode: SnapshotMode,
    ) -> Result<Value> {
        let resolved_wid = if let Some(wid) = window_id {
            Some(wid.to_string())
        } else if let Some(app_name) = app {
            self.backend
                .find_windows_by_app(app_name)
                .await?
                .into_iter()
                .next()
                .map(|w| w.id)
        } else {
            None
        };

        let cdp_ok = self.cdp.is_reachable().await;
        let caps: ApplicationCapabilities = self
            .backend
            .inspect_capabilities(resolved_wid.as_deref(), cdp_ok)
            .await?;

        let mut payload = json!({
            "capabilities": caps,
        });

        if include_snapshot {
            let snap = self
                .snapshot_desktop_scoped(SnapshotRequest {
                    window_id: Some(caps.window_id.clone()),
                    session_id: session_id.map(str::to_string),
                    mode,
                    force_refresh: false,
                    ..Default::default()
                })
                .await?;
            payload["snapshot"] = json!({
                "snapshot_id": snap.snapshot_id,
                "target_id": snap.target_id,
                "tree_hash": snap.tree_hash,
                "scope_mode": snap.scope_mode,
                "from_cache": snap.from_cache,
                "node_count": snap.nodes.len(),
                "compact": snap.to_compact_text(),
            });
        }

        if caps.cdp_available {
            if let Ok(tabs) = self.cdp.list_tabs().await {
                payload["browser_tabs"] = serde_json::to_value(tabs)?;
            }
        }

        Ok(payload)
    }

    /// Read document, control, or browser page text semantically without screenshots.
    pub async fn read_content(
        &self,
        target_ref: Option<&str>,
        selector: Option<&ElementSelector>,
        window_id: Option<&str>,
        tab_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Value> {
        let is_browser = tab_id.is_some()
            || target_ref.map(|r| r.starts_with("@w")).unwrap_or(false);
        if is_browser && self.cdp.is_enabled() {
            let info = self.cdp.get_page_info(tab_id).await?;
            let content = self
                .cdp
                .read_page_content(Some(&info.tab_id), None)
                .await
                .unwrap_or_default();
            return Ok(json!({
                "scope": "browser",
                "tab_id": info.tab_id,
                "url": info.url,
                "title": info.title,
                "content": content,
                "mechanism": "cdp:Runtime.evaluate"
            }));
        }

        let resolved_node = self
            .resolve_target_node(target_ref, selector, window_id, tab_id, session_id)
            .await?;
        let content = self
            .backend
            .read_content(resolved_node.as_ref(), window_id)
            .await?;
        Ok(json!({
            "scope": "desktop",
            "window_id": window_id.or_else(|| resolved_node.as_ref().and_then(|n| n.window_id.as_deref())),
            "target_ref": resolved_node.as_ref().map(|n| n.ref_id.as_str()),
            "content": content,
            "mechanism": "uia3:TextPattern/ValuePattern"
        }))
    }

    /// Query targeted UI elements matching a selector without returning the full accessibility tree.
    #[allow(clippy::too_many_arguments)]
    pub async fn query_ui(
        &self,
        selector: ElementSelector,
        scope: Option<RefScope>,
        window_id: Option<&str>,
        tab_id: Option<&str>,
        session_id: Option<&str>,
        focused_only: bool,
        force_refresh: bool,
    ) -> Result<Value> {
        let effective_scope = scope.unwrap_or_else(|| {
            if tab_id.is_some()
                || selector
                    .ref_id
                    .as_deref()
                    .map(|r| r.starts_with("@w"))
                    .unwrap_or(false)
            {
                RefScope::Browser
            } else {
                RefScope::Desktop
            }
        });

        if effective_scope == RefScope::Browser {
            let snap = self
                .snapshot_browser_scoped(tab_id, session_id, force_refresh)
                .await?;
            let matches: Vec<AxNode> = snap
                .nodes
                .into_iter()
                .filter(|n| (!focused_only || n.focused) && selector.matches(n))
                .collect();
            return Ok(json!({
                "scope": "browser",
                "target_id": snap.target_id,
                "from_cache": snap.from_cache,
                "count": matches.len(),
                "matches": matches,
            }));
        }

        if focused_only {
            let snap = self
                .snapshot_desktop_scoped(SnapshotRequest {
                    window_id: window_id.map(str::to_string),
                    session_id: session_id.map(str::to_string),
                    mode: SnapshotMode::Focused,
                    force_refresh,
                    ..Default::default()
                })
                .await?;
            return Ok(json!({
                "scope": "desktop",
                "target_id": snap.target_id,
                "from_cache": snap.from_cache,
                "count": snap.nodes.len(),
                "matches": snap.nodes,
            }));
        }

        // Check session cache first when not forcing refresh.
        if !force_refresh {
            let cached_matches = {
                let g = self.inner.read().await;
                let ttl = g.sessions.snapshot_ttl();
                g.sessions
                    .get(session_id)
                    .and_then(|s| s.query_cached(RefScope::Desktop, window_id, &selector, ttl))
            };
            if let Some(matches) = cached_matches {
                return Ok(json!({
                    "scope": "desktop",
                    "target_id": window_id,
                    "from_cache": true,
                    "count": matches.len(),
                    "matches": matches,
                }));
            }
        }

        let snap = self
            .snapshot_desktop_scoped(SnapshotRequest {
                window_id: window_id.map(str::to_string),
                session_id: session_id.map(str::to_string),
                mode: if selector.is_empty() {
                    SnapshotMode::Full
                } else {
                    SnapshotMode::Element
                },
                selector: if selector.is_empty() {
                    None
                } else {
                    Some(selector)
                },
                force_refresh,
                ..Default::default()
            })
            .await?;

        Ok(json!({
            "scope": "desktop",
            "target_id": snap.target_id,
            "from_cache": snap.from_cache,
            "uia_calls": snap.uia_calls,
            "count": snap.nodes.len(),
            "matches": snap.nodes,
        }))
    }

    /// Refresh or invalidate cached automation context for a session, window, or browser tab.
    pub async fn refresh_context(
        &self,
        session_id: Option<&str>,
        window_id: Option<&str>,
        include_browser: bool,
    ) -> Value {
        self.inner
            .write()
            .await
            .sessions
            .invalidate_session(session_id, window_id);
        if include_browser {
            self.cdp.invalidate_cache().await;
        }
        let scope_label = match (session_id, window_id) {
            (Some(s), Some(w)) => format!("session:{s}:window:{w}"),
            (Some(s), None) => format!("session:{s}"),
            (None, Some(w)) => format!("window:{w}"),
            (None, None) => "all".into(),
        };
        self.events.publish(DaemonEvent::CacheInvalidated {
            scope: scope_label.clone(),
            reason: "explicit context refresh".into(),
            at: Utc::now(),
        });
        json!({
            "refreshed": true,
            "scope": scope_label,
            "browser_cache_cleared": include_browser,
        })
    }

    /// Run local postcondition checks directly without performing a mutating action.
    pub async fn verify_postconditions(
        &self,
        checks: Vec<Postcondition>,
        window_id: Option<&str>,
        tab_id: Option<&str>,
    ) -> VerificationReport {
        evaluate_postconditions(
            self.backend.as_ref(),
            &self.cdp,
            &checks,
            window_id,
            tab_id,
            None,
            None,
        )
        .await
    }

    /// Retrieve execution diagnostics by `execution_id`, or summary of recent executions + cache telemetry.
    pub async fn get_diagnostics(&self, execution_id: Option<&str>, limit: usize) -> Value {
        let g = self.inner.read().await;
        let cache_metrics = g.sessions.metrics();
        let uia_calls_total = self.backend.uia_call_count();
        if let Some(eid) = execution_id {
            let found = g
                .recent_executions
                .iter()
                .find(|r| r.execution_id == eid)
                .cloned();
            return json!({
                "execution": found,
                "cache_metrics": cache_metrics,
                "uia_calls_total": uia_calls_total,
            });
        }
        let recent: Vec<Value> = g
            .recent_executions
            .iter()
            .rev()
            .take(limit.min(50))
            .map(|r| {
                json!({
                    "execution_id": r.execution_id,
                    "plan_id": r.plan_id,
                    "session_id": r.session_id,
                    "status": r.status,
                    "summary": r.summary,
                    "total_steps": r.total_steps,
                    "succeeded_steps": r.succeeded_steps,
                    "failed_steps": r.failed_steps,
                    "skipped_steps": r.skipped_steps,
                    "screenshot_count": r.screenshot_count,
                    "uia_calls": r.uia_calls,
                    "duration_ms": r.duration_ms,
                })
            })
            .collect();
        json!({
            "recent_executions": recent,
            "active_executions": g.active_executions.keys().cloned().collect::<Vec<_>>(),
            "cache_metrics": cache_metrics,
            "uia_calls_total": uia_calls_total,
        })
    }

    /// Execute a multi-step `ExecutionPlan` locally in a single invocation with ZERO intermediate LLM calls.
    pub async fn execute_plan(&self, plan: ExecutionPlan) -> PlanExecutionReport {
        let plan_start = Instant::now();
        let uia_before = self.backend.uia_call_count();
        let execution_id = Uuid::new_v4().to_string();
        let plan_id = plan
            .plan_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let session_id = plan
            .session_id
            .clone()
            .unwrap_or_else(|| DEFAULT_SESSION_ID.to_string());
        let visual_policy = plan.visual_policy.unwrap_or_else(|| {
            let eff = self.frametray.visual_policy();
            if eff == VisualPolicy::EveryAction {
                VisualPolicy::OnFailure
            } else {
                eff
            }
        });
        let guard_fg = plan
            .guard_foreground
            .unwrap_or(self.cfg.execution.guard_foreground);
        let plan_timeout = Duration::from_millis(
            plan.timeout_ms
                .unwrap_or(self.cfg.execution.default_plan_timeout_ms),
        );

        let mut trace = Vec::new();
        trace.push(TraceEntry {
            at: Utc::now(),
            step_id: None,
            phase: "validate".into(),
            detail: format!("validating plan '{}' ({} steps)", plan_id, plan.actions.len()),
        });

        // 1. Validate DAG structure and step bounds.
        if let Err(e) = validate_plan(&plan, self.cfg.execution.max_plan_steps) {
            return self
                .finalize_plan(
                    execution_id,
                    plan_id,
                    session_id,
                    PlanStatus::Failed,
                    format!("invalid execution plan: {e}"),
                    plan.actions.len(),
                    vec![],
                    0,
                    0,
                    0,
                    plan_start,
                    true,
                    Some(format!("plan validation error: {e}")),
                    vec![],
                    HashMap::new(),
                    trace,
                )
                .await;
        }

        // 2. Check global kill switch before touching anything.
        if self.inner.read().await.halted {
            return self
                .finalize_plan(
                    execution_id,
                    plan_id,
                    session_id,
                    PlanStatus::Cancelled,
                    "DeskTray is halted by kill switch; call reset to resume".into(),
                    plan.actions.len(),
                    vec![],
                    0,
                    0,
                    0,
                    plan_start,
                    true,
                    Some("kill switch halted".into()),
                    vec![],
                    HashMap::new(),
                    trace,
                )
                .await;
        }

        // 3. Pre-validate EVERY step against PolicyEngine BEFORE executing step 1.
        // A batch can never smuggle a blocked or approval-required action past policy.
        let mut approval_ids = Vec::new();
        let mut gated_results = Vec::new();
        {
            let _ = self.storage.expire_stale_approvals();
            let (decisions, ttl_secs) = {
                let g = self.inner.read().await;
                let mut out = Vec::with_capacity(plan.actions.len());
                for step in &plan.actions {
                    let req = step.to_action_request(
                        &session_id,
                        plan.application.as_deref(),
                        plan.window_id.as_deref(),
                        plan.tab_id.as_deref(),
                        &plan.initial_vars,
                        plan.dry_run,
                        plan.approved_id.as_deref(),
                    );
                    let cached_label = req.target_ref.as_deref().and_then(|r| {
                        g.sessions
                            .get(Some(&session_id))
                            .and_then(|s| match s.lookup_ref(r, req.window_id.as_deref(), g.sessions.ref_ttl()) {
                                RefLookup::Fresh(c) | RefLookup::Stale(c) => Some(c.node.name),
                                RefLookup::Missing => None,
                            })
                    });
                    let selector_label = step
                        .selector
                        .as_ref()
                        .and_then(|s| s.name.as_deref().or(s.name_contains.as_deref()));
                    let target_label = cached_label
                        .as_deref()
                        .or(selector_label)
                        .or(req.app.as_deref())
                        .or(req.url.as_deref());
                    let risk = g.policy.classify_risk(&req, target_label);
                    let dec = g.policy.evaluate(&req, target_label);
                    out.push((step.id.clone(), req, risk, dec));
                }
                (out, g.policy.approval_ttl_secs())
            };

            // Deny takes precedence over everything.
            for (step_id, req, risk, dec) in &decisions {
                if let PolicyDecision::Deny { reason } = dec {
                    gated_results.push(StepExecutionResult {
                        step_id: step_id.clone(),
                        action: req.action.as_str().to_string(),
                        status: ActionStatus::Denied,
                        skipped: false,
                        execution_ok: false,
                        verification_ok: None,
                        message: reason.clone(),
                        attempts: 0,
                        risk_level: *risk,
                        recovery_actions: vec![],
                        strategy: None,
                        verification: None,
                        visual_frame_id: None,
                        approval_id: None,
                        data: None,
                        duration_ms: 0,
                    });
                }
            }
            if !gated_results.is_empty() {
                let msg = format!(
                    "plan denied by safety policy ({} blocked step(s): {})",
                    gated_results.len(),
                    gated_results[0].message
                );
                return self
                    .finalize_plan(
                        execution_id,
                        plan_id,
                        session_id,
                        PlanStatus::Denied,
                        msg.clone(),
                        plan.actions.len(),
                        gated_results,
                        0,
                        0,
                        0,
                        plan_start,
                        true,
                        Some(msg),
                        vec![],
                        HashMap::new(),
                        trace,
                    )
                    .await;
            }

            // If any step requires human approval (and not dry_run), pause the entire batch safely.
            if !plan.dry_run {
                for (step_id, req, risk, dec) in &decisions {
                    if let PolicyDecision::RequireApproval { reason } = dec {
                        let now = Utc::now();
                        let summary = format!("plan[{plan_id}].{step_id}: {}", build_summary(req, None));
                        let approval = ApprovalRecord {
                            id: Uuid::new_v4().to_string(),
                            created_at: now,
                            expires_at: now + ChronoDuration::seconds(ttl_secs as i64),
                            status: ApprovalStatus::Pending,
                            summary: summary.clone(),
                            risk_reason: reason.clone(),
                            request: req.clone(),
                            decided_at: None,
                            decision_note: None,
                        };
                        if self.storage.insert_approval(&approval).is_ok() {
                            approval_ids.push(approval.id.clone());
                            self.events.publish(DaemonEvent::ApprovalRequested {
                                approval: Box::new(approval.clone()),
                            });
                            gated_results.push(StepExecutionResult {
                                step_id: step_id.clone(),
                                action: req.action.as_str().to_string(),
                                status: ActionStatus::WaitingApproval,
                                skipped: false,
                                execution_ok: false,
                                verification_ok: None,
                                message: format!("approval required: {reason}"),
                                attempts: 0,
                                risk_level: *risk,
                                recovery_actions: vec![],
                                strategy: None,
                                verification: None,
                                visual_frame_id: None,
                                approval_id: Some(approval.id),
                                data: None,
                                duration_ms: 0,
                            });
                        }
                    }
                }
                if !approval_ids.is_empty() {
                    self.set_activity(DaemonActivity::WaitingApproval).await;
                    let msg = format!(
                        "plan paused awaiting approval for {} sensitive step(s)",
                        approval_ids.len()
                    );
                    return self
                        .finalize_plan(
                            execution_id,
                            plan_id,
                            session_id,
                            PlanStatus::WaitingApproval,
                            msg.clone(),
                            plan.actions.len(),
                            gated_results,
                            0,
                            0,
                            0,
                            plan_start,
                            true,
                            Some(msg),
                            approval_ids,
                            HashMap::new(),
                            trace,
                        )
                        .await;
                }
            }
        }

        // 4. Dry-run mode: return validated dry-run report without touching desktop.
        if plan.dry_run {
            let steps: Vec<StepExecutionResult> = plan
                .actions
                .iter()
                .map(|s| {
                    let req = s.to_action_request(
                        &session_id,
                        plan.application.as_deref(),
                        plan.window_id.as_deref(),
                        plan.tab_id.as_deref(),
                        &plan.initial_vars,
                        true,
                        None,
                    );
                    StepExecutionResult {
                        step_id: s.id.clone(),
                        action: s.action.as_str().to_string(),
                        status: ActionStatus::DryRun,
                        skipped: false,
                        execution_ok: true,
                        verification_ok: None,
                        message: format!("[dry-run] {}", build_summary(&req, None)),
                        attempts: 0,
                        risk_level: ActionRiskLevel::Low,
                        recovery_actions: vec![],
                        strategy: None,
                        verification: None,
                        visual_frame_id: None,
                        approval_id: None,
                        data: None,
                        duration_ms: 0,
                    }
                })
                .collect();
            return self
                .finalize_plan(
                    execution_id,
                    plan_id,
                    session_id,
                    PlanStatus::DryRun,
                    format!("[dry-run] validated {} step(s)", steps.len()),
                    plan.actions.len(),
                    steps,
                    0,
                    0,
                    0,
                    plan_start,
                    false,
                    None,
                    vec![],
                    HashMap::new(),
                    trace,
                )
                .await;
        }

        // 5. Acquire execution lock and register cancellable execution handle.
        let _guard = self.act_lock.lock().await;
        let cancel = CancellationToken::new();
        {
            let mut g = self.inner.write().await;
            if g.halted {
                return self
                    .finalize_plan(
                        execution_id,
                        plan_id,
                        session_id,
                        PlanStatus::Cancelled,
                        "halted by kill switch before execution started".into(),
                        plan.actions.len(),
                        vec![],
                        0,
                        0,
                        0,
                        plan_start,
                        true,
                        Some("kill switch halted".into()),
                        vec![],
                        HashMap::new(),
                        trace,
                    )
                    .await;
            }
            g.activity = DaemonActivity::Acting;
            g.active_cancel = Some(cancel.clone());
            g.active_executions
                .insert(execution_id.clone(), cancel.clone());
        }
        self.events.publish(DaemonEvent::ActivityChanged {
            activity: DaemonActivity::Acting,
            at: Utc::now(),
        });
        self.events.publish(DaemonEvent::PlanStarted {
            execution_id: execution_id.clone(),
            session_id: session_id.clone(),
            step_count: plan.actions.len(),
            at: Utc::now(),
        });

        let mut vars = plan.initial_vars.clone();
        let mut outputs: HashMap<String, Value> = HashMap::new();
        let mut step_outcomes: HashMap<String, bool> = HashMap::new();
        let mut step_results: Vec<StepExecutionResult> = Vec::with_capacity(plan.actions.len());
        let mut active_window_id = plan.window_id.clone();
        let mut active_tab_id = plan.tab_id.clone();
        let mut active_app = plan.application.clone();
        let mut last_checkpoint: Option<RecoveryCheckpoint> = Some(
            capture_checkpoint(self.backend.as_ref(), "plan_start", active_tab_id.clone()).await,
        );
        let mut recovery_attempts = 0u32;
        let mut screenshot_count = 0usize;
        let mut stopped_early = false;
        let mut timed_out = false;
        let mut cancelled_flag = false;
        let mut needs_reasoning = false;
        let mut escalation_reason: Option<String> = None;

        for step in &plan.actions {
            if cancel.is_cancelled() || self.inner.read().await.halted {
                cancelled_flag = true;
                trace.push(TraceEntry {
                    at: Utc::now(),
                    step_id: Some(step.id.clone()),
                    phase: "cancelled".into(),
                    detail: "execution cancelled before step".into(),
                });
                break;
            }
            if plan_start.elapsed() >= plan_timeout {
                timed_out = true;
                needs_reasoning = true;
                escalation_reason = Some(format!(
                    "plan exceeded timeout of {}ms before step '{}'",
                    plan_timeout.as_millis(),
                    step.id
                ));
                break;
            }

            if stopped_early {
                step_results.push(skipped_step_result(step, "skipped after earlier failure"));
                step_outcomes.insert(step.id.clone(), false);
                continue;
            }

            // Check upstream dependencies.
            if let Some(failed_dep) = step
                .depends_on
                .iter()
                .find(|d| step_outcomes.get(*d) != Some(&true))
            {
                step_results.push(skipped_step_result(
                    step,
                    &format!("skipped because dependency '{failed_dep}' did not succeed"),
                ));
                step_outcomes.insert(step.id.clone(), false);
                continue;
            }

            // Evaluate optional conditional guard locally.
            if let Some(ref cond) = step.condition {
                let cond_ok = self
                    .eval_step_condition(
                        cond,
                        &step_outcomes,
                        &vars,
                        active_window_id.as_deref(),
                        active_tab_id.as_deref(),
                    )
                    .await;
                if !cond_ok {
                    trace.push(TraceEntry {
                        at: Utc::now(),
                        step_id: Some(step.id.clone()),
                        phase: "condition".into(),
                        detail: "step condition evaluated false; skipping".into(),
                    });
                    step_results.push(skipped_step_result(step, "condition evaluated false"));
                    step_outcomes.insert(step.id.clone(), true);
                    continue;
                }
            }

            // Capture recovery checkpoint when requested.
            if step.checkpoint {
                last_checkpoint = Some(
                    capture_checkpoint(
                        self.backend.as_ref(),
                        format!("before:{}", step.id),
                        active_tab_id.clone(),
                    )
                    .await,
                );
            }

            // Evaluate step preconditions locally before executing.
            if !step.preconditions.is_empty() {
                let pre_checks: Vec<Postcondition> = step
                    .preconditions
                    .iter()
                    .map(|p| interpolate_postcondition(p, &vars))
                    .collect();
                let pre_report = evaluate_postconditions(
                    self.backend.as_ref(),
                    &self.cdp,
                    &pre_checks,
                    active_window_id.as_deref(),
                    active_tab_id.as_deref(),
                    None,
                    None,
                )
                .await;
                if !pre_report.all_passed {
                    let detail = pre_report
                        .results
                        .iter()
                        .filter(|r| !r.passed)
                        .map(|r| format!("{}: {}", r.check, r.detail))
                        .collect::<Vec<_>>()
                        .join("; ");
                    step_results.push(StepExecutionResult {
                        step_id: step.id.clone(),
                        action: step.action.as_str().to_string(),
                        status: ActionStatus::Failed,
                        skipped: false,
                        execution_ok: false,
                        verification_ok: Some(false),
                        message: format!("precondition failed: {detail}"),
                        attempts: 0,
                        risk_level: ActionRiskLevel::Low,
                        recovery_actions: vec![],
                        strategy: None,
                        verification: Some(pre_report),
                        visual_frame_id: None,
                        approval_id: None,
                        data: None,
                        duration_ms: 0,
                    });
                    step_outcomes.insert(step.id.clone(), false);
                    let fail_policy = effective_failure_policy(step.on_failure, plan.stop_on_failure);
                    if fail_policy == StepFailurePolicy::Stop {
                        stopped_early = true;
                        needs_reasoning = true;
                        escalation_reason = Some(format!(
                            "precondition failed on step '{}': {detail}",
                            step.id
                        ));
                    }
                    continue;
                }
            }

            // Execute the step with deterministic retry/recovery & local postcondition verification.
            let step_start = Instant::now();
            let req = step.to_action_request(
                &session_id,
                active_app.as_deref(),
                active_window_id.as_deref(),
                active_tab_id.as_deref(),
                &vars,
                false,
                plan.approved_id.as_deref(),
            );
            let step_timeout = Duration::from_millis(
                step.timeout_ms
                    .unwrap_or(self.cfg.execution.default_step_timeout_ms),
            );
            let max_attempts = match &step.retry {
                Some(r) => {
                    if step.action.is_safe_to_retry() || r.allow_non_idempotent {
                        r.max_attempts.max(1)
                    } else {
                        1
                    }
                }
                None => {
                    if step.action.is_safe_to_retry() {
                        self.cfg.execution.default_retry_attempts.max(1)
                    } else {
                        1
                    }
                }
            };
            let retry_delay = Duration::from_millis(
                step.retry
                    .as_ref()
                    .map(|r| r.delay_ms)
                    .unwrap_or(self.cfg.execution.retry_delay_ms),
            );

            let mut attempts = 0u32;
            let mut recovery_actions: Vec<String> = Vec::new();
            let mut final_exec_ok = false;
            let mut final_ver_report: Option<VerificationReport> = None;
            let mut final_outcome: Option<StrategyOutcome> = None;
            let mut last_error: Option<String> = None;

            while attempts < max_attempts {
                attempts += 1;
                if cancel.is_cancelled() {
                    cancelled_flag = true;
                    break;
                }

                // Foreground drift guard before raw keyboard/mouse input.
                if guard_fg && matches!(req.action, ActionKind::PressKeys | ActionKind::ClickPoint | ActionKind::TypeText) && req.target_ref.is_none() && req.selector.is_none() {
                    if let Some(ref expected) = active_app {
                        if let Some(fg) = self.backend.get_foreground_window().await.ok().flatten() {
                            let fg_norm = normalize_app_name(&fg.process_name);
                            let exp_norm = normalize_app_name(expected);
                            let title_match = fg.title.to_ascii_lowercase().contains(&exp_norm);
                            if !fg_norm.contains(&exp_norm) && !title_match {
                                // Attempt deterministic refocus before failing!
                                if let Some(ref wid) = active_window_id {
                                    if self.backend.focus_window(wid).await.is_ok() {
                                        recovery_attempts += 1;
                                        recovery_actions.push(format!(
                                            "refocused target window '{}' after unexpected foreground '{}'",
                                            wid, fg.process_name
                                        ));
                                    }
                                } else if let Ok(wins) = self.backend.find_windows_by_app(expected).await {
                                    if let Some(w) = wins.first() {
                                        if self.backend.focus_window(&w.id).await.is_ok() {
                                            active_window_id = Some(w.id.clone());
                                            recovery_attempts += 1;
                                            recovery_actions.push(format!(
                                                "refocused '{}' window '{}' after foreground drift",
                                                expected, w.id
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Resolve element node if target_ref or selector is provided.
                let resolved_node = match self
                    .resolve_target_node(
                        req.target_ref.as_deref(),
                        req.selector.as_ref(),
                        req.window_id.as_deref(),
                        req.tab_id.as_deref(),
                        Some(&session_id),
                    )
                    .await
                {
                    Ok(n) => n,
                    Err(e) => {
                        last_error = Some(e.to_string());
                        if attempts < max_attempts {
                            recovery_attempts += 1;
                            recovery_actions.push(format!("refreshed snapshot before retry: {e}"));
                            let _ = self
                                .snapshot_desktop_scoped(SnapshotRequest {
                                    window_id: active_window_id.clone(),
                                    session_id: Some(session_id.clone()),
                                    mode: SnapshotMode::Full,
                                    force_refresh: true,
                                    ..Default::default()
                                })
                                .await;
                            tokio::time::sleep(retry_delay).await;
                            continue;
                        }
                        break;
                    }
                };

                // Re-check resolved label against PolicyEngine in case a dynamic selector resolved to a risky button!
                if let Some(ref n) = resolved_node {
                    let dec = self
                        .inner
                        .read()
                        .await
                        .policy
                        .evaluate(&req, Some(&n.name));
                    if !matches!(dec, PolicyDecision::Allow) {
                        last_error = Some(format!(
                            "resolved control '{}' blocked by safety policy: {:?}",
                            n.name, dec
                        ));
                        break;
                    }
                }

                let exec_fut = execute_adaptive(
                    self.backend.as_ref(),
                    &self.cdp,
                    &req,
                    resolved_node.as_ref(),
                    req.tab_id.as_deref().or(active_tab_id.as_deref()),
                );

                let exec_res = tokio::select! {
                    _ = cancel.cancelled() => Err(anyhow!("cancelled")),
                    r = tokio::time::timeout(step_timeout, exec_fut) => match r {
                        Ok(inner) => inner,
                        Err(_) => Err(anyhow!("step '{}' timed out after {}ms", step.id, step_timeout.as_millis())),
                    }
                };

                match exec_res {
                    Ok(outcome) => {
                        // Invalidate affected session cache on mutating actions.
                        if req.action.is_mutating() {
                            let scope = if is_browser_action(&req, resolved_node.as_ref()) {
                                RefScope::Browser
                            } else {
                                RefScope::Desktop
                            };
                            self.inner.write().await.sessions.handle_ui_event(
                                UiChangeEvent::ActionMutated {
                                    scope,
                                    target_id: if scope == RefScope::Browser {
                                        active_tab_id.clone()
                                    } else {
                                        active_window_id.clone()
                                    },
                                },
                            );
                        }

                        // Track updated window_id / tab_id from step output!
                        if let Some(ref data) = outcome.data {
                            if let Some(wid) = data.get("window_id").and_then(Value::as_str) {
                                active_window_id = Some(wid.to_string());
                            }
                            if let Some(tid) = data
                                .get("tab_id")
                                .or_else(|| data.pointer("/tab/id"))
                                .and_then(Value::as_str)
                            {
                                active_tab_id = Some(tid.to_string());
                            }
                        }
                        if matches!(req.action, ActionKind::OpenApp | ActionKind::EnsureAppOpen) {
                            if let Some(ref a) = req.app {
                                active_app = Some(a.clone());
                            }
                        }

                        final_exec_ok = true;
                        if outcome.visual_fallback_recommended {
                            needs_reasoning = true;
                            escalation_reason = Some(outcome.strategy.reason.clone());
                        }
                        final_outcome = Some(outcome);

                        // Local postcondition verification (zero LLM calls).
                        if !step.postconditions.is_empty() {
                            let checks: Vec<Postcondition> = step
                                .postconditions
                                .iter()
                                .map(|p| interpolate_postcondition(p, &vars))
                                .collect();
                            let ver = evaluate_postconditions(
                                self.backend.as_ref(),
                                &self.cdp,
                                &checks,
                                active_window_id.as_deref(),
                                active_tab_id.as_deref(),
                                None,
                                None,
                            )
                            .await;
                            let ver_ok = ver.all_passed;
                            final_ver_report = Some(ver);
                            if ver_ok {
                                break;
                            } else if attempts < max_attempts {
                                recovery_attempts += 1;
                                recovery_actions.push(format!(
                                    "postcondition failed on attempt {attempts}; retrying safe step"
                                ));
                                tokio::time::sleep(retry_delay).await;
                                continue;
                            } else {
                                last_error = Some("postcondition verification failed".into());
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    Err(e) => {
                        last_error = Some(e.to_string());
                        if cancel.is_cancelled() {
                            cancelled_flag = true;
                            break;
                        }
                        if attempts < max_attempts {
                            recovery_attempts += 1;
                            recovery_actions.push(format!(
                                "attempt {attempts} failed ({e}); retrying after {}ms",
                                retry_delay.as_millis()
                            ));
                            tokio::time::sleep(retry_delay).await;
                        }
                    }
                }
            }

            let verification_ok = final_ver_report.as_ref().map(|v| v.all_passed);
            let step_passed = final_exec_ok
                && verification_ok.unwrap_or(true)
                && !final_outcome
                    .as_ref()
                    .map(|o| o.visual_fallback_recommended)
                    .unwrap_or(false);

            // Visual inspection policy: capture ONLY on failure or explicit checkpoint (zero unnecessary screenshots!).
            let visual_frame = self
                .frametray
                .capture_for_policy(
                    visual_policy,
                    !step_passed,
                    step.visual_checkpoint,
                    &format!("plan:{}:{}", plan_id, step.id),
                )
                .await;
            if visual_frame.is_some() {
                screenshot_count += 1;
            }

            // Capture step output variable for downstream interpolation (`{{var}}`).
            let step_data = final_outcome.as_ref().and_then(|o| o.data.clone());
            if step_passed {
                if let Some(ref var_name) = step.save_output_as {
                    if let Some(ref d) = step_data {
                        outputs.insert(var_name.clone(), d.clone());
                        if let Some(text_val) = d
                            .get("content")
                            .or_else(|| d.get("url"))
                            .or_else(|| d.get("window_id"))
                            .or_else(|| d.get("tab_id"))
                            .and_then(Value::as_str)
                        {
                            vars.insert(var_name.clone(), text_val.to_string());
                        } else {
                            vars.insert(var_name.clone(), d.to_string());
                        }
                    }
                }
            }

            let status = if cancelled_flag {
                ActionStatus::Aborted
            } else if step_passed {
                ActionStatus::Executed
            } else {
                ActionStatus::Failed
            };

            let tier_used = final_outcome
                .as_ref()
                .map(|o| o.strategy.tier)
                .unwrap_or(ExecutionTier::NativeSemantic);

            let message = if step_passed {
                final_outcome
                    .as_ref()
                    .map(|o| o.strategy.reason.clone())
                    .unwrap_or_else(|| format!("{} succeeded", step.action.as_str()))
            } else if let Some(ref err) = last_error {
                err.clone()
            } else if let Some(ref o) = final_outcome {
                o.strategy.reason.clone()
            } else {
                format!("step '{}' failed", step.id)
            };

            let step_dur = step_start.elapsed().as_millis() as u64;
            trace.push(TraceEntry {
                at: Utc::now(),
                step_id: Some(step.id.clone()),
                phase: if step_passed { "completed" } else { "failed" }.into(),
                detail: format!("{} ({tier_used}, {step_dur}ms): {message}", step.action.as_str()),
            });

            self.events.publish(DaemonEvent::PlanStepCompleted {
                execution_id: execution_id.clone(),
                step_id: step.id.clone(),
                action: step.action.as_str().to_string(),
                status,
                tier: tier_used,
                duration_ms: step_dur,
                at: Utc::now(),
            });

            let risk_level = self.inner.read().await.policy.classify_risk(&req, None);
            step_results.push(StepExecutionResult {
                step_id: step.id.clone(),
                action: step.action.as_str().to_string(),
                status,
                skipped: false,
                execution_ok: final_exec_ok,
                verification_ok,
                message: message.clone(),
                attempts,
                risk_level,
                recovery_actions,
                strategy: final_outcome.map(|o| o.strategy),
                verification: final_ver_report,
                visual_frame_id: visual_frame.and_then(|f| f.frame_id),
                approval_id: None,
                data: step_data,
                duration_ms: step_dur,
            });
            step_outcomes.insert(step.id.clone(), step_passed);

            if !step_passed {
                let fail_policy = effective_failure_policy(step.on_failure, plan.stop_on_failure);
                match fail_policy {
                    StepFailurePolicy::RecoverCheckpoint => {
                        if let Some(ref cp) = last_checkpoint {
                            let ok = restore_checkpoint(self.backend.as_ref(), &self.cdp, cp).await;
                            recovery_attempts += 1;
                            trace.push(TraceEntry {
                                at: Utc::now(),
                                step_id: Some(step.id.clone()),
                                phase: "recovery".into(),
                                detail: format!("checkpoint '{}' restore ok={ok}", cp.label),
                            });
                        }
                    }
                    StepFailurePolicy::Continue => {}
                    StepFailurePolicy::Stop | StepFailurePolicy::Inherit => {
                        stopped_early = true;
                        needs_reasoning = true;
                        if escalation_reason.is_none() {
                            escalation_reason = Some(format!("step '{}' failed: {message}", step.id));
                        }
                    }
                }
            }
        }

        // Cleanup active execution state.
        {
            let mut g = self.inner.write().await;
            g.active_cancel = None;
            g.active_executions.remove(&execution_id);
            if !g.halted {
                let pending = self.storage.count_pending_approvals().unwrap_or(0);
                g.activity = if pending > 0 {
                    DaemonActivity::WaitingApproval
                } else {
                    DaemonActivity::Idle
                };
            }
        }

        let succeeded = step_results
            .iter()
            .filter(|s| !s.skipped && s.status == ActionStatus::Executed)
            .count();
        let failed = step_results
            .iter()
            .filter(|s| !s.skipped && s.status != ActionStatus::Executed)
            .count();
        let skipped = step_results.iter().filter(|s| s.skipped).count();

        let status = if cancelled_flag {
            PlanStatus::Cancelled
        } else if timed_out {
            PlanStatus::TimedOut
        } else if failed == 0 {
            PlanStatus::Completed
        } else if succeeded > 0 {
            PlanStatus::PartialSuccess
        } else {
            PlanStatus::Failed
        };

        let uia_delta = self.backend.uia_call_count().saturating_sub(uia_before);
        let summary = format!(
            "plan '{}' {:?}: {}/{} succeeded, {} failed, {} skipped ({}ms, {} uia calls, {} screenshots)",
            plan_id,
            status,
            succeeded,
            plan.actions.len(),
            failed,
            skipped,
            plan_start.elapsed().as_millis(),
            uia_delta,
            screenshot_count
        );

        self.finalize_plan(
            execution_id,
            plan_id,
            session_id,
            status,
            summary,
            plan.actions.len(),
            step_results,
            recovery_attempts,
            screenshot_count,
            uia_delta,
            plan_start,
            needs_reasoning,
            escalation_reason,
            vec![],
            outputs,
            trace,
        )
        .await
    }

    /// Execute a single action through safety policy, kill-switch cancellation, adaptive strategy,
    /// policy-governed verification, and audit logging (100% backward-compatible with v0.1).
    pub async fn execute(&self, req: ActionRequest) -> ActionResult {
        let start = Instant::now();
        let _guard = self.act_lock.lock().await;
        let _ = self.storage.expire_stale_approvals();

        let audit_id = Uuid::new_v4().to_string();
        let session_id = req.session_id.as_deref().unwrap_or(DEFAULT_SESSION_ID);

        // Check kill switch before doing anything.
        let halted = self.inner.read().await.halted;
        if halted {
            return self
                .finalize_result(
                    &audit_id,
                    &req,
                    "kill_switch",
                    ActionStatus::Aborted,
                    "DeskTray is halted by kill switch; call reset to resume".into(),
                    None,
                    None,
                    None,
                    None,
                    Some(start.elapsed().as_millis() as u64),
                    Some(false),
                    None,
                )
                .await;
        }

        // Resolve ref target (`@eN` or `@wN`) or semantic selector, with smart reacquisition on stale ref.
        let resolved_node = match self
            .resolve_target_node(
                req.target_ref.as_deref(),
                req.selector.as_ref(),
                req.window_id.as_deref(),
                req.tab_id.as_deref(),
                Some(session_id),
            )
            .await
        {
            Ok(n) => n,
            Err(e) => {
                return self
                    .finalize_result(
                        &audit_id,
                        &req,
                        req.target_ref.as_deref().unwrap_or("unknown"),
                        ActionStatus::Failed,
                        e.to_string(),
                        None,
                        None,
                        None,
                        None,
                        Some(start.elapsed().as_millis() as u64),
                        Some(false),
                        None,
                    )
                    .await;
            }
        };

        let target_label = resolved_node
            .as_ref()
            .map(|n| n.name.as_str())
            .or(req.app.as_deref())
            .or(req.url.as_deref());

        let summary = build_summary(&req, resolved_node.as_ref());

        // Evaluate hard local safety policy.
        let (decision, ttl_secs) = {
            let g = self.inner.read().await;
            (
                g.policy.evaluate(&req, target_label),
                g.policy.approval_ttl_secs(),
            )
        };

        match decision {
            PolicyDecision::Deny { reason } => {
                return self
                    .finalize_result(
                        &audit_id,
                        &req,
                        target_label.unwrap_or("desktop"),
                        ActionStatus::Denied,
                        reason,
                        None,
                        None,
                        None,
                        None,
                        Some(start.elapsed().as_millis() as u64),
                        Some(false),
                        None,
                    )
                    .await;
            }
            PolicyDecision::RequireApproval { reason } if !req.dry_run => {
                let now = Utc::now();
                let approval = ApprovalRecord {
                    id: Uuid::new_v4().to_string(),
                    created_at: now,
                    expires_at: now + ChronoDuration::seconds(ttl_secs as i64),
                    status: ApprovalStatus::Pending,
                    summary: summary.clone(),
                    risk_reason: reason.clone(),
                    request: req.clone(),
                    decided_at: None,
                    decision_note: None,
                };
                if let Err(e) = self.storage.insert_approval(&approval) {
                    return self
                        .finalize_result(
                            &audit_id,
                            &req,
                            target_label.unwrap_or("desktop"),
                            ActionStatus::Failed,
                            format!("failed to persist approval request: {e}"),
                            None,
                            None,
                            None,
                            None,
                            Some(start.elapsed().as_millis() as u64),
                            Some(false),
                            None,
                        )
                        .await;
                }
                self.set_activity(DaemonActivity::WaitingApproval).await;
                self.events.publish(DaemonEvent::ApprovalRequested {
                    approval: Box::new(approval.clone()),
                });
                return self
                    .finalize_result(
                        &audit_id,
                        &req,
                        target_label.unwrap_or("desktop"),
                        ActionStatus::WaitingApproval,
                        format!("approval required: {reason}"),
                        Some(approval.id),
                        None,
                        Some(json!({ "summary": summary })),
                        None,
                        Some(start.elapsed().as_millis() as u64),
                        Some(false),
                        None,
                    )
                    .await;
            }
            _ => {}
        }

        if req.dry_run {
            return self
                .finalize_result(
                    &audit_id,
                    &req,
                    target_label.unwrap_or("desktop"),
                    ActionStatus::DryRun,
                    format!("[dry-run] would perform: {summary}"),
                    None,
                    None,
                    None,
                    None,
                    Some(start.elapsed().as_millis() as u64),
                    Some(true),
                    None,
                )
                .await;
        }

        // Reuse cached pre-action tree hash when fresh to avoid redundant full UIA walks!
        let is_browser = is_browser_action(&req, resolved_node.as_ref());
        let cached_tab_id = if is_browser && req.tab_id.is_none() {
            self.inner
                .read()
                .await
                .sessions
                .get(Some(session_id))
                .and_then(|s| s.active_browser_tab_id.clone())
        } else {
            req.tab_id.clone()
        };

        let pre_tree_hash = if !req.skip_verify && req.action.is_mutating() {
            let cached_pre = self.inner.write().await.sessions.get_fresh_snapshot(
                Some(session_id),
                if is_browser {
                    RefScope::Browser
                } else {
                    RefScope::Desktop
                },
                if is_browser {
                    cached_tab_id.as_deref()
                } else {
                    req.window_id.as_deref()
                },
            );
            if let Some(s) = cached_pre {
                Some(s.tree_hash)
            } else if is_browser {
                self.cdp
                    .capture_ax_tree(cached_tab_id.as_deref(), self.cfg.backend.max_ax_nodes)
                    .await
                    .ok()
                    .map(|s| s.tree_hash)
            } else {
                self.backend
                    .capture_ax_tree(
                        req.window_id.as_deref(),
                        self.cfg.backend.max_ax_nodes,
                        self.cfg.backend.max_ax_depth,
                    )
                    .await
                    .ok()
                    .map(|s| s.tree_hash)
            }
        } else {
            None
        };

        let visual_policy = self.frametray.visual_policy();
        let pre_frame = if !req.skip_verify && visual_policy == VisualPolicy::EveryAction {
            self.frametray
                .capture_verification_frame(&format!("pre:{}", req.action.as_str()))
                .await
        } else {
            None
        };

        let cancel = CancellationToken::new();
        {
            let mut g = self.inner.write().await;
            g.activity = DaemonActivity::Acting;
            g.active_cancel = Some(cancel.clone());
        }
        self.events.publish(DaemonEvent::ActivityChanged {
            activity: DaemonActivity::Acting,
            at: Utc::now(),
        });

        let exec_res = tokio::select! {
            _ = cancel.cancelled() => Err(anyhow!("aborted by kill switch")),
            r = execute_adaptive(
                self.backend.as_ref(),
                &self.cdp,
                &req,
                resolved_node.as_ref(),
                cached_tab_id.as_deref(),
            ) => r,
        };

        {
            let mut g = self.inner.write().await;
            g.active_cancel = None;
            if !g.halted {
                let pending = self.storage.count_pending_approvals().unwrap_or(0);
                g.activity = if pending > 0 {
                    DaemonActivity::WaitingApproval
                } else {
                    DaemonActivity::Idle
                };
            }
        }

        match exec_res {
            Err(e) => {
                let status = if cancel.is_cancelled() {
                    ActionStatus::Aborted
                } else {
                    ActionStatus::Failed
                };
                // Diagnostic capture on failure only if visual policy permits (OnFailure/Checkpoints/EveryAction).
                let diag_frame = self
                    .frametray
                    .capture_for_policy(
                        visual_policy,
                        true,
                        false,
                        &format!("fail:{}", req.action.as_str()),
                    )
                    .await;
                let verification = diag_frame.map(|f| VerificationInfo {
                    tree_changed: None,
                    pre_tree_hash,
                    post_tree_hash: None,
                    frametray_reachable: true,
                    pre_frame_id: pre_frame.and_then(|pf| pf.frame_id),
                    post_frame_id: f.frame_id,
                    visual_changed: None,
                    verification_ok: Some(false),
                    checks: vec![],
                    duration_ms: None,
                });
                self.finalize_result(
                    &audit_id,
                    &req,
                    target_label.unwrap_or("desktop"),
                    status,
                    e.to_string(),
                    None,
                    verification,
                    None,
                    None,
                    Some(start.elapsed().as_millis() as u64),
                    Some(false),
                    Some(false),
                )
                .await
            }
            Ok(outcome) => {
                if req.action.is_mutating() {
                    self.inner
                        .write()
                        .await
                        .sessions
                        .handle_ui_event(UiChangeEvent::ActionMutated {
                            scope: if is_browser {
                                RefScope::Browser
                            } else {
                                RefScope::Desktop
                            },
                            target_id: if is_browser {
                                cached_tab_id.clone()
                            } else {
                                req.window_id.clone()
                            },
                        });
                }

                let verification = if !req.skip_verify && req.action.is_mutating() {
                    let ver_start = Instant::now();
                    if self.cfg.backend.verify_delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(self.cfg.backend.verify_delay_ms))
                            .await;
                    }
                    let post_tree_hash = if is_browser {
                        self.snapshot_browser_scoped(
                            cached_tab_id.as_deref(),
                            Some(session_id),
                            true,
                        )
                        .await
                        .ok()
                        .map(|s| s.tree_hash)
                    } else {
                        self.snapshot_desktop_scoped(SnapshotRequest {
                            window_id: req.window_id.clone(),
                            session_id: Some(session_id.to_string()),
                            mode: SnapshotMode::Full,
                            force_refresh: true,
                            ..Default::default()
                        })
                        .await
                        .ok()
                        .map(|s| s.tree_hash)
                    };
                    let tree_changed = match (&pre_tree_hash, &post_tree_hash) {
                        (Some(a), Some(b)) => Some(a != b),
                        _ => None,
                    };
                    let post_frame = if visual_policy == VisualPolicy::EveryAction {
                        self.frametray
                            .capture_verification_frame(&format!("post:{}", req.action.as_str()))
                            .await
                    } else {
                        None
                    };
                    let visual_changed = match (&pre_frame, &post_frame) {
                        (Some(a), Some(b)) => match (&a.dhash, &b.dhash) {
                            (Some(ha), Some(hb)) => Some(ha != hb),
                            _ => None,
                        },
                        _ => None,
                    };
                    let frametray_reachable = pre_frame.is_some() || post_frame.is_some();
                    Some(VerificationInfo {
                        tree_changed,
                        pre_tree_hash,
                        post_tree_hash,
                        frametray_reachable,
                        pre_frame_id: pre_frame.and_then(|f| f.frame_id),
                        post_frame_id: post_frame.and_then(|f| f.frame_id),
                        visual_changed,
                        verification_ok: Some(true),
                        checks: vec![],
                        duration_ms: Some(ver_start.elapsed().as_millis() as u64),
                    })
                } else {
                    None
                };

                let ver_ok = verification.as_ref().and_then(|v| v.verification_ok);
                self.finalize_result(
                    &audit_id,
                    &req,
                    target_label.unwrap_or("desktop"),
                    ActionStatus::Executed,
                    summary,
                    None,
                    verification,
                    outcome.data,
                    Some(outcome.strategy),
                    Some(start.elapsed().as_millis() as u64),
                    Some(true),
                    ver_ok,
                )
                .await
            }
        }
    }

    /// Resolve a target node from `@eN`/`@wN` ref (with automatic reacquisition if stale) or `ElementSelector`.
    async fn resolve_target_node(
        &self,
        target_ref: Option<&str>,
        selector: Option<&ElementSelector>,
        window_id: Option<&str>,
        tab_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Option<AxNode>> {
        if let Some(r) = target_ref {
            let lookup = self.inner.write().await.sessions.lookup_ref(
                session_id,
                r,
                if r.starts_with("@w") {
                    tab_id
                } else {
                    window_id
                },
            );
            match lookup {
                RefLookup::Fresh(cached) => return Ok(Some(cached.node)),
                RefLookup::Stale(cached) => {
                    // Smart deterministic reacquisition without requiring an LLM round trip!
                    if !r.starts_with("@w") {
                        let hint = cached.to_locator_hint();
                        if let Ok(Some(reacquired)) = self.backend.reacquire_node(&hint).await {
                            self.inner
                                .write()
                                .await
                                .sessions
                                .get_or_create(session_id)
                                .update_reacquired_ref(r, reacquired.clone());
                            return Ok(Some(reacquired));
                        }
                        // Fallback: check if the window still exists; if closed, fail clearly!
                        let wins = self.backend.list_windows().await.unwrap_or_default();
                        if !wins.iter().any(|w| w.id == cached.window_id) {
                            return Err(anyhow!(
                                "stale ref '{r}': target window '{}' was closed",
                                cached.window_id
                            ));
                        }
                    } else if let Ok(snap) =
                        self.snapshot_browser_scoped(tab_id, session_id, true).await
                    {
                        if let Some(reacquired) = snap.nodes.into_iter().find(|n| {
                            (cached.node.backend_id.is_some()
                                && n.backend_id == cached.node.backend_id)
                                || (n.role == cached.node.role && n.name == cached.node.name)
                        }) {
                            return Ok(Some(reacquired));
                        }
                    }
                    // If element could not be reacquired cleanly, surface a clear stale-ref error.
                    return Err(anyhow!(
                        "stale ref '{r}' could not be reacquired; refresh snapshot"
                    ));
                }
                RefLookup::Missing => {
                    return Err(anyhow!(
                        "stale or unknown ref '{r}'; capture a fresh snapshot first"
                    ));
                }
            }
        }

        if let Some(sel) = selector {
            if !sel.is_empty() {
                let cached = {
                    let g = self.inner.read().await;
                    let ttl = g.sessions.snapshot_ttl();
                    g.sessions
                        .get(session_id)
                        .and_then(|s| s.query_cached(RefScope::Desktop, window_id, sel, ttl))
                };
                if let Some(mut list) = cached {
                    if let Some(idx) = sel.index {
                        if let Some(n) = list.get(idx).cloned() {
                            return Ok(Some(n));
                        }
                    } else if !list.is_empty() {
                        return Ok(Some(list.remove(0)));
                    }
                }
                let snap = self
                    .snapshot_desktop_scoped(SnapshotRequest {
                        window_id: window_id.map(str::to_string),
                        session_id: session_id.map(str::to_string),
                        mode: SnapshotMode::Element,
                        selector: Some(sel.clone()),
                        force_refresh: true,
                        ..Default::default()
                    })
                    .await?;
                if let Some(n) = snap.nodes.into_iter().next() {
                    return Ok(Some(n));
                }
                return Err(anyhow!("no UI control matched selector"));
            }
        }

        Ok(None)
    }

    async fn eval_step_condition(
        &self,
        cond: &StepCondition,
        step_outcomes: &HashMap<String, bool>,
        vars: &HashMap<String, String>,
        active_window_id: Option<&str>,
        active_tab_id: Option<&str>,
    ) -> bool {
        match cond {
            StepCondition::Always => true,
            StepCondition::IfStepSucceeded { step_id } => {
                step_outcomes.get(step_id) == Some(&true)
            }
            StepCondition::IfStepFailed { step_id } => {
                step_outcomes.get(step_id) == Some(&false)
            }
            StepCondition::IfVarEquals { var, value } => {
                vars.get(var).map(|v| v == value).unwrap_or(false)
            }
            StepCondition::IfVarContains { var, substring } => vars
                .get(var)
                .map(|v| v.contains(substring.as_str()))
                .unwrap_or(false),
            StepCondition::IfVarTruthy { var } => vars
                .get(var)
                .map(|v| !v.trim().is_empty() && v != "false" && v != "0")
                .unwrap_or(false),
            StepCondition::IfCheck { check } => {
                let interp = interpolate_postcondition(check, vars);
                evaluate_postconditions(
                    self.backend.as_ref(),
                    &self.cdp,
                    &[interp],
                    active_window_id,
                    active_tab_id,
                    None,
                    None,
                )
                .await
                .all_passed
            }
        }
    }

    /// Approve or reject a pending action created in `confirm` mode.
    /// If approved, the queued action executes immediately.
    pub async fn decide_approval(
        &self,
        id: &str,
        approve: bool,
        note: Option<String>,
    ) -> Result<(ApprovalRecord, Option<ActionResult>)> {
        let _ = self.storage.expire_stale_approvals();
        let existing = self
            .storage
            .get_approval(id)?
            .ok_or_else(|| anyhow!("approval '{id}' not found"))?;
        if existing.status != ApprovalStatus::Pending {
            return Err(anyhow!(
                "approval '{id}' is already {}",
                existing.status
            ));
        }

        let new_status = if approve {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Rejected
        };
        let updated = self
            .storage
            .update_approval_status(id, new_status, note.as_deref())?
            .ok_or_else(|| anyhow!("approval '{id}' vanished"))?;

        self.events.publish(DaemonEvent::ApprovalDecided {
            id: id.to_string(),
            status: new_status,
            at: Utc::now(),
        });

        let exec_result = if approve {
            let mut req = updated.request.clone();
            req.approved_id = Some(id.to_string());
            Some(self.execute(req).await)
        } else {
            let pending = self.storage.count_pending_approvals().unwrap_or(0);
            if pending == 0 && !self.inner.read().await.halted {
                self.set_activity(DaemonActivity::Idle).await;
            }
            None
        };

        Ok((updated, exec_result))
    }

    pub fn list_approvals(&self, only_pending: bool, limit: usize) -> Result<Vec<ApprovalRecord>> {
        let _ = self.storage.expire_stale_approvals();
        self.storage.list_approvals(only_pending, limit)
    }

    pub fn list_audit(&self, limit: usize) -> Result<Vec<AuditRecord>> {
        self.storage.list_audit(limit)
    }

    pub fn search_audit(&self, query: &str, limit: usize) -> Result<Vec<AuditRecord>> {
        self.storage.search_audit(query, limit)
    }

    pub fn create_webhook(
        &self,
        url: String,
        secret: String,
        events: Vec<String>,
    ) -> Result<WebhookRecord> {
        let hook = WebhookRecord {
            id: Uuid::new_v4().to_string(),
            url,
            secret,
            events: if events.is_empty() {
                vec!["*".into()]
            } else {
                events
            },
            enabled: true,
            created_at: Utc::now(),
        };
        self.storage.insert_webhook(&hook)?;
        Ok(hook)
    }

    async fn set_activity(&self, activity: DaemonActivity) {
        {
            let mut g = self.inner.write().await;
            g.activity = activity;
        }
        self.events.publish(DaemonEvent::ActivityChanged {
            activity,
            at: Utc::now(),
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_plan(
        &self,
        execution_id: String,
        plan_id: String,
        session_id: String,
        status: PlanStatus,
        summary: String,
        total_steps: usize,
        steps: Vec<StepExecutionResult>,
        recovery_attempts: u32,
        screenshot_count: usize,
        uia_calls: u64,
        started: Instant,
        needs_agent_reasoning: bool,
        escalation_reason: Option<String>,
        approval_ids: Vec<String>,
        outputs: HashMap<String, Value>,
        trace: Vec<TraceEntry>,
    ) -> PlanExecutionReport {
        let succeeded_steps = steps
            .iter()
            .filter(|s| !s.skipped && matches!(s.status, ActionStatus::Executed | ActionStatus::DryRun))
            .count();
        let failed_steps = steps
            .iter()
            .filter(|s| !s.skipped && !matches!(s.status, ActionStatus::Executed | ActionStatus::DryRun))
            .count();
        let skipped_steps = steps.iter().filter(|s| s.skipped).count();
        let duration_ms = started.elapsed().as_millis() as u64;

        let report = PlanExecutionReport {
            execution_id: execution_id.clone(),
            plan_id: plan_id.clone(),
            session_id,
            status,
            summary: summary.clone(),
            total_steps,
            succeeded_steps,
            failed_steps,
            skipped_steps,
            recovery_attempts,
            screenshot_count,
            uia_calls,
            duration_ms,
            needs_agent_reasoning,
            escalation_reason,
            approval_ids,
            outputs,
            steps,
            trace,
        };

        // Store in bounded diagnostics ring buffer.
        {
            let mut g = self.inner.write().await;
            let cap = self.cfg.execution.max_stored_executions.max(10);
            while g.recent_executions.len() >= cap {
                g.recent_executions.pop_front();
            }
            g.recent_executions.push_back(report.clone());
        }

        // Write a concise audit record for the entire plan execution.
        let audit = AuditRecord {
            id: execution_id.clone(),
            created_at: Utc::now(),
            action: "execute_plan".into(),
            target: plan_id,
            status: format!("{status:?}").to_ascii_lowercase(),
            summary,
            request_json: json!({ "execution_id": execution_id, "total_steps": total_steps }).to_string(),
            response_json: serde_json::to_string(&report).unwrap_or_default(),
            frametray_frame_id: report
                .steps
                .iter()
                .rev()
                .find_map(|s| s.visual_frame_id.clone()),
        };
        let _ = self.storage.insert_audit(&audit);

        self.events.publish(DaemonEvent::PlanCompleted {
            execution_id,
            succeeded: succeeded_steps,
            failed: failed_steps,
            skipped: skipped_steps,
            duration_ms,
            at: Utc::now(),
        });

        report
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_result(
        &self,
        audit_id: &str,
        req: &ActionRequest,
        target: &str,
        status: ActionStatus,
        message: String,
        approval_id: Option<String>,
        verification: Option<VerificationInfo>,
        data: Option<serde_json::Value>,
        strategy: Option<StrategyRecord>,
        duration_ms: Option<u64>,
        execution_ok: Option<bool>,
        verification_ok: Option<bool>,
    ) -> ActionResult {
        let frametray_frame_id = verification
            .as_ref()
            .and_then(|v| v.post_frame_id.clone());
        let result = ActionResult {
            audit_id: audit_id.to_string(),
            status,
            message: message.clone(),
            approval_id,
            verification,
            data,
            strategy,
            duration_ms,
            execution_ok,
            verification_ok,
        };
        let audit = AuditRecord {
            id: audit_id.to_string(),
            created_at: Utc::now(),
            action: req.action.as_str().to_string(),
            target: target.to_string(),
            status: status.to_string(),
            summary: message.clone(),
            request_json: serde_json::to_string(req).unwrap_or_default(),
            response_json: serde_json::to_string(&result).unwrap_or_default(),
            frametray_frame_id,
        };
        let _ = self.storage.insert_audit(&audit);
        self.events.publish(DaemonEvent::ActionExecuted {
            audit_id: audit_id.to_string(),
            action: req.action.as_str().to_string(),
            status,
            summary: message,
            at: Utc::now(),
        });
        result
    }
}

fn effective_failure_policy(step_pol: StepFailurePolicy, stop_on_failure: bool) -> StepFailurePolicy {
    match step_pol {
        StepFailurePolicy::Inherit => {
            if stop_on_failure {
                StepFailurePolicy::Stop
            } else {
                StepFailurePolicy::Continue
            }
        }
        other => other,
    }
}

fn skipped_step_result(step: &PlanStep, reason: &str) -> StepExecutionResult {
    StepExecutionResult {
        step_id: step.id.clone(),
        action: step.action.as_str().to_string(),
        status: ActionStatus::DryRun,
        skipped: true,
        execution_ok: false,
        verification_ok: None,
        message: reason.to_string(),
        attempts: 0,
        risk_level: ActionRiskLevel::ReadOnly,
        recovery_actions: vec![],
        strategy: None,
        verification: None,
        visual_frame_id: None,
        approval_id: None,
        data: None,
        duration_ms: 0,
    }
}

fn is_browser_action(req: &ActionRequest, node: Option<&AxNode>) -> bool {
    matches!(
        req.action,
        ActionKind::BrowserNavigate
            | ActionKind::BrowserClick
            | ActionKind::BrowserType
            | ActionKind::BrowserNewTab
            | ActionKind::BrowserCloseTab
            | ActionKind::BrowserCloseOtherTabs
            | ActionKind::BrowserActivateTab
            | ActionKind::BrowserBookmark
            | ActionKind::BrowserReadPage
    ) || node
        .map(|n| n.scope == RefScope::Browser)
        .unwrap_or(false)
        || req
            .target_ref
            .as_deref()
            .map(|r| r.starts_with("@w"))
            .unwrap_or(false)
}

fn build_summary(req: &ActionRequest, node: Option<&AxNode>) -> String {
    match req.action {
        ActionKind::OpenApp => format!("open_app({})", req.app.as_deref().unwrap_or("?")),
        ActionKind::EnsureAppOpen => {
            format!("ensure_app_open({})", req.app.as_deref().unwrap_or("?"))
        }
        ActionKind::OpenUrl => format!("open_url({})", req.url.as_deref().unwrap_or("?")),
        ActionKind::BrowserNavigate => {
            format!("browser_navigate({})", req.url.as_deref().unwrap_or("?"))
        }
        _ => {
            let target = node
                .map(|n| format!("{} {}(\"{}\")", n.ref_id, n.role, n.name))
                .or_else(|| req.target_ref.clone())
                .or_else(|| req.window_id.clone())
                .unwrap_or_else(|| "focused".to_string());
            if let Some(ref txt) = req.text {
                let clipped: String = txt.chars().take(40).collect();
                format!("{} {} text=\"{}\"", req.action.as_str(), target, clipped)
            } else {
                format!("{} {}", req.action.as_str(), target)
            }
        }
    }
}
