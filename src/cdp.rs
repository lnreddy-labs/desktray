//! Zero-Playwright raw Chrome DevTools Protocol (CDP) WebSocket client.
//!
//! Connects directly to a running Chrome/Edge instance exposing `--remote-debugging-port=<port>`,
//! discovers tabs via `/json/list`, extracts compact `Accessibility.getFullAXTree` snapshots
//! indexed as `@w1..@wN`, and executes DOM/input actions on a single WebSocket session per call
//! with `DOM.scrollIntoViewIfNeeded` + `DOM.getBoxModel` and automatic JS fallback.

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

use crate::config::CdpConfig;
use crate::models::{ActionKind, AxNode, AxSnapshot, BrowserTab, RefScope};
use crate::platform::compute_tree_hash;

#[derive(Clone)]
pub struct CdpClient {
    cfg: CdpConfig,
    http: reqwest::Client,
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

/// Persistent single-tab CDP WebSocket session so `DOM.enable` / `DOM.focus` state
/// persists across related commands within one action.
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

    async fn node_center(&mut self, backend_dom_id: i64) -> Result<(f64, f64)> {
        let _ = self.call("DOM.enable", json!({})).await;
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

    async fn close(mut self) {
        let _ = self.socket.close(None).await;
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
        Self { cfg, http }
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

    /// List open page tabs via `GET /json/list`.
    pub async fn list_tabs(&self) -> Result<Vec<BrowserTab>> {
        self.ensure_enabled()?;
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

        Ok(targets
            .into_iter()
            .filter(|t| t.target_type == "page")
            .map(|t| BrowserTab {
                id: t.id,
                title: t.title,
                url: t.url,
                tab_type: t.target_type,
                ws_url: t.ws_url,
            })
            .collect())
    }

    /// Open a new tab directly via CDP `PUT /json/new?<url>`.
    pub async fn open_tab(&self, target_url: &str) -> Result<BrowserTab> {
        self.ensure_enabled()?;
        let endpoint = format!("{}/json/new?{}", self.cfg.base_url(), target_url);
        let t: CdpTarget = self
            .http
            .put(&endpoint)
            .send()
            .await
            .with_context(|| format!("failed to open CDP tab at {endpoint}"))?
            .error_for_status()?
            .json()
            .await?;
        Ok(BrowserTab {
            id: t.id,
            title: t.title,
            url: t.url,
            tab_type: t.target_type,
            ws_url: t.ws_url,
        })
    }

    /// Navigate a tab (or first active page tab) to `url`.
    pub async fn navigate(&self, tab_id: Option<&str>, url: &str) -> Result<BrowserTab> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .as_deref()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut session = CdpSession::connect(ws, self.cmd_timeout()).await?;
        session.call("Page.navigate", json!({ "url": url })).await?;
        session.close().await;
        Ok(tab)
    }

    /// Capture a compact, ref-indexed browser accessibility tree (`@w1..@wN`).
    pub async fn capture_ax_tree(
        &self,
        tab_id: Option<&str>,
        max_nodes: usize,
    ) -> Result<AxSnapshot> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .as_deref()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut session = CdpSession::connect(ws, self.cmd_timeout()).await?;
        let res = session
            .call("Accessibility.getFullAXTree", json!({}))
            .await?;
        session.close().await;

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
            .as_deref()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut session = CdpSession::connect(ws, self.cmd_timeout()).await?;

        let box_res = session.node_center(backend_dom_id).await;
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
                    if let Err(e) = session
                        .call(
                            "Input.dispatchMouseEvent",
                            json!({ "type": "mousePressed", "x": cx, "y": cy, "button": button, "clickCount": i }),
                        )
                        .await
                    {
                        err = Some(e);
                        break;
                    }
                    if let Err(e) = session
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
            let object_id = session.resolve_object_id(backend_dom_id).await?;
            let fn_decl = match kind {
                ActionKind::DoubleClick => {
                    "function() { this.scrollIntoView({block:'center'}); this.dispatchEvent(new MouseEvent('dblclick', {bubbles:true, cancelable:true})); }"
                }
                ActionKind::RightClick => {
                    "function() { this.scrollIntoView({block:'center'}); this.dispatchEvent(new MouseEvent('contextmenu', {bubbles:true, cancelable:true})); }"
                }
                _ => "function() { this.scrollIntoView({block:'center'}); this.click(); }",
            };
            let res = session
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
                session.close().await;
                return Err(anyhow!("JS fallback click threw: {exc}"));
            }
        }

        session.close().await;
        Ok(())
    }

    /// Focus a browser element by `backendDOMNodeId`.
    pub async fn focus_node(&self, tab_id: Option<&str>, backend_dom_id: i64) -> Result<()> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .as_deref()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut session = CdpSession::connect(ws, self.cmd_timeout()).await?;
        let _ = session.call("DOM.enable", json!({})).await;
        if session
            .call(
                "DOM.focus",
                json!({ "backendNodeId": backend_dom_id }),
            )
            .await
            .is_err()
        {
            let object_id = session.resolve_object_id(backend_dom_id).await?;
            session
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
        session.close().await;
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
            .as_deref()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let mut session = CdpSession::connect(ws, self.cmd_timeout()).await?;
        let _ = session.call("DOM.enable", json!({})).await;
        let _ = session
            .call(
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": backend_dom_id }),
            )
            .await;

        let focused = session
            .call(
                "DOM.focus",
                json!({ "backendNodeId": backend_dom_id }),
            )
            .await
            .is_ok();

        if focused && !replace {
            session
                .call("Input.insertText", json!({ "text": text }))
                .await?;
        } else {
            // JS fallback for elements where DOM.focus fails or when replace=true (set_value).
            let object_id = session.resolve_object_id(backend_dom_id).await?;
            let fn_decl = if replace {
                "function(val) { this.focus(); if ('value' in this) { this.value = val; } else { this.textContent = val; } this.dispatchEvent(new Event('input', {bubbles:true})); this.dispatchEvent(new Event('change', {bubbles:true})); }"
            } else {
                "function(val) { this.focus(); if ('value' in this) { this.value = (this.value || '') + val; } else { this.textContent = (this.textContent || '') + val; } this.dispatchEvent(new Event('input', {bubbles:true})); this.dispatchEvent(new Event('change', {bubbles:true})); }"
            };
            session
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
        session.close().await;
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
