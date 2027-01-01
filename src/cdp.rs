//! Zero-Playwright raw Chrome DevTools Protocol (CDP) WebSocket client.
//!
//! Features:
//! - Persistent pooled WebSocket sessions per tab (eliminates repeated TCP/WS handshakes)
//! - Short-TTL cached tab enumeration with automatic invalidation
//! - Tab lifecycle management (`list_tabs`, `open_tab`, `close_tab`, `activate_tab`, `close_other_tabs`)
//! - Fast page-state inspection (`get_page_info`, `read_page_content`) without full AX tree dumps
//! - Compact `Accessibility.getFullAXTree` snapshots (`@w1..@wN`)
//! - `DOM.scrollIntoViewIfNeeded` + `DOM.getBoxModel` + `Input.dispatchMouseEvent` with automatic JS fallback

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

use crate::config::CdpConfig;
use crate::models::{ActionKind, AxNode, AxSnapshot, BrowserTab, RefScope, SnapshotMode};
use crate::platform::compute_tree_hash;

/// Fast browser page metadata retrieved without capturing the full accessibility tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserPageInfo {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub ready_state: String,
}

type CachedTabList = Arc<Mutex<Option<(Instant, Vec<BrowserTab>)>>>;

#[derive(Clone)]
pub struct CdpClient {
    cfg: CdpConfig,
    http: reqwest::Client,
    pool: Arc<Mutex<HashMap<String, PooledSession>>>,
    tab_cache: CachedTabList,
}

#[derive(Debug, Deserialize)]
struct CdpTarget {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "type", default)]
    target_type: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    ws_url: Option<String>,
}

struct PooledSession {
    session: CdpSession,
    dom_enabled: bool,
    last_used: Instant,
}

/// Persistent single-tab CDP WebSocket session so `DOM.enable` / `DOM.focus` state
/// persists across related commands and across batch steps.
struct CdpSession {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    timeout: Duration,
    next_id: u64,
}

impl CdpSession {
    async fn connect(ws_url: &str, timeout: Duration) -> Result<Self> {
        let (socket, _) = connect_async(ws_url)
            .await
            .with_context(|| format!("failed to connect CDP WebSocket {ws_url}"))?;
        Ok(Self {
            socket,
            timeout,
            next_id: 1,
        })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.socket
            .send(Message::Text(payload.to_string().into()))
            .await
            .with_context(|| format!("failed to send CDP command {method}"))?;

        let socket = &mut self.socket;
        tokio::time::timeout(self.timeout, async {
            while let Some(msg) = socket.next().await {
                let msg = msg.context("CDP WebSocket read error")?;
                if let Message::Text(txt) = msg {
                    let v: Value = serde_json::from_str(&txt)?;
                    if v.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = v.get("error") {
                            return Err(anyhow!("CDP {method} failed: {err}"));
                        }
                        return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
            }
            Err(anyhow!("CDP WebSocket closed before response to {method}"))
        })
        .await
        .with_context(|| format!("CDP command {method} timed out"))?
    }

    async fn node_center(&mut self, backend_dom_id: i64, dom_enabled: &mut bool) -> Result<(f64, f64)> {
        if !*dom_enabled {
            let _ = self.call("DOM.enable", json!({})).await;
            *dom_enabled = true;
        }
        let _ = self
            .call(
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": backend_dom_id }),
            )
            .await;
        let box_res = self
            .call(
                "DOM.getBoxModel",
                json!({ "backendNodeId": backend_dom_id }),
            )
            .await?;
        let content = box_res
            .pointer("/model/content")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("DOM.getBoxModel returned no content quad"))?;
        if content.len() < 8 {
            return Err(anyhow!("DOM.getBoxModel returned invalid quad"));
        }
        let xs = [0, 2, 4, 6]
            .into_iter()
            .filter_map(|i| content[i].as_f64())
            .sum::<f64>()
            / 4.0;
        let ys = [1, 3, 5, 7]
            .into_iter()
            .filter_map(|i| content[i].as_f64())
            .sum::<f64>()
            / 4.0;
        Ok((xs, ys))
    }

    async fn resolve_object_id(&mut self, backend_dom_id: i64) -> Result<String> {
        let resolved = self
            .call(
                "DOM.resolveNode",
                json!({ "backendNodeId": backend_dom_id }),
            )
            .await?;
        resolved
            .pointer("/object/objectId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("DOM.resolveNode returned no objectId for node {backend_dom_id}"))
    }
}

impl CdpClient {
    pub fn new(cfg: CdpConfig) -> Self {
        let timeout = Duration::from_millis(cfg.request_timeout_ms.max(500));
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(1200))
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            cfg,
            http,
            pool: Arc::new(Mutex::new(HashMap::new())),
            tab_cache: Arc::new(Mutex::new(None)),
        }
    }

    pub fn base_url(&self) -> String {
        self.cfg.base_url()
    }

    pub fn is_enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn cmd_timeout(&self) -> Duration {
        Duration::from_millis(self.cfg.request_timeout_ms.max(1000))
    }

    fn pool_idle_ttl(&self) -> Duration {
        Duration::from_secs(self.cfg.pool_idle_timeout_secs.max(5))
    }

    fn tab_cache_ttl(&self) -> Duration {
        Duration::from_millis(self.cfg.tab_cache_ttl_ms)
    }

    /// Clear cached tabs and pooled WebSocket sessions (e.g. on context refresh).
    pub async fn invalidate_cache(&self) {
        *self.tab_cache.lock().await = None;
        self.pool.lock().await.clear();
    }

    async fn invalidate_tab_cache(&self) {
        *self.tab_cache.lock().await = None;
    }

    async fn take_or_connect(&self, ws_url: &str) -> Result<PooledSession> {
        let idle_ttl = self.pool_idle_ttl();
        {
            let mut pool = self.pool.lock().await;
            pool.retain(|_, v| v.last_used.elapsed() <= idle_ttl);
            if let Some(mut pooled) = pool.remove(ws_url) {
                pooled.last_used = Instant::now();
                return Ok(pooled);
            }
        }
        let session = CdpSession::connect(ws_url, self.cmd_timeout()).await?;
        Ok(PooledSession {
            session,
            dom_enabled: false,
            last_used: Instant::now(),
        })
    }

    async fn return_to_pool(&self, ws_url: String, mut pooled: PooledSession) {
        pooled.last_used = Instant::now();
        self.pool.lock().await.insert(ws_url, pooled);
    }

    /// Check if Chrome's CDP endpoint is reachable without failing.
    pub async fn is_reachable(&self) -> bool {
        if !self.cfg.enabled {
            return false;
        }
        let url = format!("{}/json/version", self.cfg.base_url());
        self.http
            .get(url)
            .timeout(Duration::from_millis(700))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// List open page tabs via `GET /json/list` (uses short-TTL cache when fresh).
    pub async fn list_tabs(&self) -> Result<Vec<BrowserTab>> {
        self.list_tabs_opt(false).await
    }

    pub async fn list_tabs_opt(&self, force_refresh: bool) -> Result<Vec<BrowserTab>> {
        self.ensure_enabled()?;
        if !force_refresh && !self.tab_cache_ttl().is_zero() {
            let guard = self.tab_cache.lock().await;
            if let Some((at, ref tabs)) = *guard {
                if at.elapsed() <= self.tab_cache_ttl() {
                    return Ok(tabs.clone());
                }
            }
        }

        let url = format!("{}/json/list", self.cfg.base_url());
        let targets: Vec<CdpTarget> = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("failed to reach Chrome CDP at {url}"))?
            .error_for_status()
            .context("Chrome CDP /json/list returned non-2xx (if Chrome already owns port 9222, launch a dedicated CDP profile on e.g. 9229)")?
            .json()
            .await
            .context("failed to parse Chrome CDP /json/list JSON")?;

        let tabs: Vec<BrowserTab> = targets
            .into_iter()
            .filter(|t| t.target_type == "page")
            .map(|t| BrowserTab {
                id: t.id,
                title: t.title,
                url: t.url,
                tab_type: t.target_type,
                ws_url: t.ws_url,
            })
            .collect();

        *self.tab_cache.lock().await = Some((Instant::now(), tabs.clone()));
        Ok(tabs)
    }

    /// Open a new tab directly via CDP `PUT /json/new?<url>`.
    pub async fn open_tab(&self, target_url: &str) -> Result<BrowserTab> {
        self.ensure_enabled()?;
        let endpoint = if target_url.is_empty() {
            format!("{}/json/new", self.cfg.base_url())
        } else {
            format!("{}/json/new?{}", self.cfg.base_url(), target_url)
        };
        let t: CdpTarget = self
            .http
            .put(&endpoint)
            .send()
            .await
            .with_context(|| format!("failed to open CDP tab at {endpoint}"))?
            .error_for_status()?
            .json()
            .await?;
        self.invalidate_tab_cache().await;
        Ok(BrowserTab {
            id: t.id,
            title: t.title,
            url: t.url,
            tab_type: t.target_type,
            ws_url: t.ws_url,
        })
    }

    /// Close a specific Chrome tab via `GET /json/close/{tab_id}`.
    pub async fn close_tab(&self, tab_id: &str) -> Result<()> {
        self.ensure_enabled()?;
        let endpoint = format!("{}/json/close/{tab_id}", self.cfg.base_url());
        self.http
            .get(&endpoint)
            .send()
            .await
            .with_context(|| format!("failed to close CDP tab '{tab_id}'"))?
            .error_for_status()?;
        self.invalidate_tab_cache().await;
        self.pool.lock().await.retain(|k, _| !k.ends_with(tab_id));
        Ok(())
    }

    /// Activate/bring a Chrome tab to the front via `GET /json/activate/{tab_id}`.
    pub async fn activate_tab(&self, tab_id: &str) -> Result<()> {
        self.ensure_enabled()?;
        let endpoint = format!("{}/json/activate/{tab_id}", self.cfg.base_url());
        self.http
            .get(&endpoint)
            .send()
            .await
            .with_context(|| format!("failed to activate CDP tab '{tab_id}'"))?
            .error_for_status()?;
        Ok(())
    }

    /// Close all open page tabs except the kept tab (defaults to the first tab).
    pub async fn close_other_tabs(&self, keep_tab_id: Option<&str>) -> Result<Vec<String>> {
        let tabs = self.list_tabs_opt(true).await?;
        if tabs.len() <= 1 {
            return Ok(vec![]);
        }
        let keep_id = keep_tab_id
            .map(str::to_string)
            .unwrap_or_else(|| tabs[0].id.clone());
        let mut closed = Vec::new();
        for tab in tabs {
            if tab.id != keep_id {
                self.close_tab(&tab.id).await?;
                closed.push(tab.id);
            }
        }
        let _ = self.activate_tab(&keep_id).await;
        Ok(closed)
    }

    /// Navigate a tab (or first active page tab) to `url`.
    pub async fn navigate(&self, tab_id: Option<&str>, url: &str) -> Result<BrowserTab> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .clone()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut pooled = self.take_or_connect(&ws).await?;
        let res = pooled
            .session
            .call("Page.navigate", json!({ "url": url }))
            .await;
        match res {
            Ok(_) => {
                self.return_to_pool(ws, pooled).await;
                self.invalidate_tab_cache().await;
                Ok(tab)
            }
            Err(_) => {
                // Retry once on fresh WebSocket if pooled socket was closed by Chrome.
                let mut fresh = CdpSession::connect(&ws, self.cmd_timeout()).await?;
                fresh.call("Page.navigate", json!({ "url": url })).await?;
                self.return_to_pool(
                    ws,
                    PooledSession {
                        session: fresh,
                        dom_enabled: false,
                        last_used: Instant::now(),
                    },
                )
                .await;
                self.invalidate_tab_cache().await;
                Ok(tab)
            }
        }
    }

    /// Fast URL, title, and document.readyState lookup via `Runtime.evaluate` (no full AX tree).
    pub async fn get_page_info(&self, tab_id: Option<&str>) -> Result<BrowserPageInfo> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .clone()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut pooled = self.take_or_connect(&ws).await?;
        let eval = pooled
            .session
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": "({ url: location.href, title: document.title, readyState: document.readyState })",
                    "returnByValue": true
                }),
            )
            .await;
        match eval {
            Ok(v) => {
                self.return_to_pool(ws, pooled).await;
                let obj = v.pointer("/result/value");
                Ok(BrowserPageInfo {
                    tab_id: tab.id,
                    url: obj
                        .and_then(|o| o.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or(&tab.url)
                        .to_string(),
                    title: obj
                        .and_then(|o| o.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or(&tab.title)
                        .to_string(),
                    ready_state: obj
                        .and_then(|o| o.get("readyState"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string(),
                })
            }
            Err(_) => {
                // Fallback to `/json/list` metadata if Runtime.evaluate isn't supported.
                Ok(BrowserPageInfo {
                    tab_id: tab.id,
                    url: tab.url,
                    title: tab.title,
                    ready_state: "unknown".into(),
                })
            }
        }
    }

    /// Read visible page text (or a specific CSS selector's text) directly via CDP `Runtime.evaluate`.
    pub async fn read_page_content(
        &self,
        tab_id: Option<&str>,
        selector: Option<&str>,
    ) -> Result<String> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .clone()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let expr = if let Some(sel) = selector {
            let escaped = serde_json::to_string(sel).unwrap_or_else(|_| "\"body\"".into());
            format!(
                "(() => {{ const el = document.querySelector({escaped}); return el ? (el.innerText || el.value || el.textContent || '') : ''; }})()"
            )
        } else {
            "(document.body ? (document.body.innerText || document.body.textContent || '') : '')"
                .to_string()
        };
        let mut pooled = self.take_or_connect(&ws).await?;
        let res = pooled
            .session
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
            )
            .await?;
        self.return_to_pool(ws, pooled).await;
        Ok(res
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Capture a compact, ref-indexed browser accessibility tree (`@w1..@wN`).
    pub async fn capture_ax_tree(
        &self,
        tab_id: Option<&str>,
        max_nodes: usize,
    ) -> Result<AxSnapshot> {
        let start = Instant::now();
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .clone()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut pooled = self.take_or_connect(&ws).await?;
        let res = match pooled
            .session
            .call("Accessibility.getFullAXTree", json!({}))
            .await
        {
            Ok(v) => {
                self.return_to_pool(ws, pooled).await;
                v
            }
            Err(_) => {
                let mut fresh = CdpSession::connect(&ws, self.cmd_timeout()).await?;
                let v = fresh.call("Accessibility.getFullAXTree", json!({})).await?;
                self.return_to_pool(
                    ws,
                    PooledSession {
                        session: fresh,
                        dom_enabled: false,
                        last_used: Instant::now(),
                    },
                )
                .await;
                v
            }
        };

        let raw_nodes = res
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut nodes = Vec::new();
        let mut truncated = false;
        for raw in raw_nodes {
            if raw.get("ignored").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            let role = raw
                .pointer("/role/value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let name = raw
                .pointer("/name/value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let value = raw
                .pointer("/value/value")
                .and_then(Value::as_str)
                .map(str::to_string);
            let interactive = is_interactive_ax_role(&role);
            if !interactive && name.is_empty() {
                continue;
            }
            if nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            let backend_dom_id = raw
                .get("backendDOMNodeId")
                .and_then(Value::as_i64)
                .map(|id| id.to_string());
            nodes.push(AxNode {
                ref_id: format!("@w{}", nodes.len() + 1),
                scope: RefScope::Browser,
                role,
                name,
                value,
                automation_id: None,
                enabled: true,
                focused: false,
                interactive,
                depth: 0,
                bounds: None,
                backend_id: backend_dom_id,
                class_name: None,
                is_offscreen: None,
                pid: None,
                window_id: Some(tab.id.clone()),
                supported_patterns: vec!["CDP".into()],
                is_toggled: None,
                is_expanded: None,
                is_selected: None,
            });
        }
        let tree_hash = compute_tree_hash(&nodes);
        Ok(AxSnapshot {
            snapshot_id: Uuid::new_v4().to_string(),
            scope: RefScope::Browser,
            target_id: tab.id,
            title: tab.title,
            captured_at: Utc::now(),
            tree_hash,
            truncated,
            nodes,
            pid: None,
            process_name: Some("chrome.exe".into()),
            scope_mode: SnapshotMode::Full,
            from_cache: false,
            uia_calls: 1,
            duration_ms: start.elapsed().as_millis() as u64,
        })
    }

    /// Click a browser element by its `backendDOMNodeId`:
    /// tries `DOM.scrollIntoViewIfNeeded` + `DOM.getBoxModel` + `Input.dispatchMouseEvent`,
    /// and automatically falls back to `DOM.resolveNode` + `Runtime.callFunctionOn` JS click.
    pub async fn click_node(&self, tab_id: Option<&str>, backend_dom_id: i64) -> Result<()> {
        self.click_node_kind(tab_id, backend_dom_id, ActionKind::Click)
            .await
    }

    pub async fn click_node_kind(
        &self,
        tab_id: Option<&str>,
        backend_dom_id: i64,
        kind: ActionKind,
    ) -> Result<()> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .clone()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut pooled = self.take_or_connect(&ws).await?;

        let box_res = pooled
            .session
            .node_center(backend_dom_id, &mut pooled.dom_enabled)
            .await;
        let click_res = match box_res {
            Ok((cx, cy)) => {
                let button = if kind == ActionKind::RightClick {
                    "right"
                } else {
                    "left"
                };
                let clicks = if kind == ActionKind::DoubleClick { 2 } else { 1 };
                let mut err = None;
                for i in 1..=clicks {
                    if let Err(e) = pooled
                        .session
                        .call(
                            "Input.dispatchMouseEvent",
                            json!({ "type": "mousePressed", "x": cx, "y": cy, "button": button, "clickCount": i }),
                        )
                        .await
                    {
                        err = Some(e);
                        break;
                    }
                    if let Err(e) = pooled
                        .session
                        .call(
                            "Input.dispatchMouseEvent",
                            json!({ "type": "mouseReleased", "x": cx, "y": cy, "button": button, "clickCount": i }),
                        )
                        .await
                    {
                        err = Some(e);
                        break;
                    }
                }
                match err {
                    None => Ok(()),
                    Some(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };

        if let Err(box_err) = click_res {
            tracing::debug!(
                "CDP box-model click failed for backendDOMNodeId={backend_dom_id} ({box_err}); falling back to JS click"
            );
            let object_id = pooled.session.resolve_object_id(backend_dom_id).await?;
            let fn_decl = match kind {
                ActionKind::DoubleClick => {
                    "function() { this.scrollIntoView({block:'center'}); this.dispatchEvent(new MouseEvent('dblclick', {bubbles:true, cancelable:true})); }"
                }
                ActionKind::RightClick => {
                    "function() { this.scrollIntoView({block:'center'}); this.dispatchEvent(new MouseEvent('contextmenu', {bubbles:true, cancelable:true})); }"
                }
                _ => "function() { this.scrollIntoView({block:'center'}); this.click(); }",
            };
            let res = pooled
                .session
                .call(
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "functionDeclaration": fn_decl,
                        "userGesture": true,
                        "returnByValue": true
                    }),
                )
                .await?;
            if let Some(exc) = res.get("exceptionDetails") {
                return Err(anyhow!("JS fallback click threw: {exc}"));
            }
        }

        self.return_to_pool(ws, pooled).await;
        Ok(())
    }

    /// Focus a browser element by `backendDOMNodeId`.
    pub async fn focus_node(&self, tab_id: Option<&str>, backend_dom_id: i64) -> Result<()> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .clone()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut pooled = self.take_or_connect(&ws).await?;
        if !pooled.dom_enabled {
            let _ = pooled.session.call("DOM.enable", json!({})).await;
            pooled.dom_enabled = true;
        }
        if pooled
            .session
            .call("DOM.focus", json!({ "backendNodeId": backend_dom_id }))
            .await
            .is_err()
        {
            let object_id = pooled.session.resolve_object_id(backend_dom_id).await?;
            pooled
                .session
                .call(
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "functionDeclaration": "function() { this.scrollIntoView({block:'center'}); this.focus(); }",
                        "userGesture": true,
                    }),
                )
                .await?;
        }
        self.return_to_pool(ws, pooled).await;
        Ok(())
    }

    /// Focus a browser element by `backendDOMNodeId` and insert text (or set value cleanly).
    pub async fn type_into_node(
        &self,
        tab_id: Option<&str>,
        backend_dom_id: i64,
        text: &str,
        replace: bool,
    ) -> Result<()> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .clone()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut pooled = self.take_or_connect(&ws).await?;
        if !pooled.dom_enabled {
            let _ = pooled.session.call("DOM.enable", json!({})).await;
            pooled.dom_enabled = true;
        }
        let _ = pooled
            .session
            .call(
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": backend_dom_id }),
            )
            .await;

        let focused = pooled
            .session
            .call("DOM.focus", json!({ "backendNodeId": backend_dom_id }))
            .await
            .is_ok();

        if focused && !replace {
            pooled
                .session
                .call("Input.insertText", json!({ "text": text }))
                .await?;
        } else {
            let object_id = pooled.session.resolve_object_id(backend_dom_id).await?;
            let fn_decl = if replace {
                "function(val) { this.focus(); if ('value' in this) { this.value = val; } else { this.textContent = val; } this.dispatchEvent(new Event('input', {bubbles:true})); this.dispatchEvent(new Event('change', {bubbles:true})); }"
            } else {
                "function(val) { this.focus(); if ('value' in this) { this.value = (this.value || '') + val; } else { this.textContent = (this.textContent || '') + val; } this.dispatchEvent(new Event('input', {bubbles:true})); this.dispatchEvent(new Event('change', {bubbles:true})); }"
            };
            pooled
                .session
                .call(
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "functionDeclaration": fn_decl,
                        "arguments": [{ "value": text }],
                        "userGesture": true,
                        "returnByValue": true
                    }),
                )
                .await?;
        }
        self.return_to_pool(ws, pooled).await;
        Ok(())
    }

    async fn resolve_tab(&self, tab_id: Option<&str>) -> Result<BrowserTab> {
        let tabs = self.list_tabs().await?;
        if let Some(id) = tab_id {
            tabs.into_iter()
                .find(|t| t.id == id)
                .ok_or_else(|| anyhow!("browser tab '{id}' not found"))
        } else {
            tabs.into_iter()
                .next()
                .ok_or_else(|| anyhow!("no open Chrome page tabs found via CDP"))
        }
    }

    fn ensure_enabled(&self) -> Result<()> {
        if !self.cfg.enabled {
            return Err(anyhow!("CDP browser control is disabled in config"));
        }
        Ok(())
    }
}

fn is_interactive_ax_role(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "link"
            | "textbox"
            | "searchbox"
            | "combobox"
            | "checkbox"
            | "radio"
            | "menuitem"
            | "tab"
            | "listbox"
            | "option"
            | "switch"
    )
}
