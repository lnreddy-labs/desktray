//! Zero-Playwright raw Chrome DevTools Protocol (CDP) WebSocket client.
//!
//! Connects directly to a running Chrome/Edge instance exposing `--remote-debugging-port=9222`,
//! discovers tabs via `/json/list`, extracts compact `Accessibility.getFullAXTree` snapshots
//! indexed as `@w1..@wN`, and executes DOM/input actions directly over WebSocket.

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use uuid::Uuid;

use crate::config::CdpConfig;
use crate::models::{AxNode, AxSnapshot, BrowserTab, Rect, RefScope};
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
            .context("Chrome CDP /json/list returned non-2xx")?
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
        self.send_command(ws, "Page.navigate", json!({ "url": url }))
            .await?;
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
        let res = self
            .send_command(ws, "Accessibility.getFullAXTree", json!({}))
            .await?;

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

    /// Click a browser element by its `backendDOMNodeId` using CDP box model + mouse dispatch.
    pub async fn click_node(&self, tab_id: Option<&str>, backend_dom_id: i64) -> Result<()> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .as_deref()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        let (cx, cy) = self.node_center(ws, backend_dom_id).await?;
        self.send_command(
            ws,
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": cx, "y": cy, "button": "left", "clickCount": 1 }),
        )
        .await?;
        self.send_command(
            ws,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": cx, "y": cy, "button": "left", "clickCount": 1 }),
        )
        .await?;
        Ok(())
    }

    /// Focus a browser element by `backendDOMNodeId` and insert text via `Input.insertText`.
    pub async fn type_into_node(
        &self,
        tab_id: Option<&str>,
        backend_dom_id: i64,
        text: &str,
    ) -> Result<()> {
        let tab = self.resolve_tab(tab_id).await?;
        let ws = tab
            .ws_url
            .as_deref()
            .ok_or_else(|| anyhow!("tab '{}' exposes no webSocketDebuggerUrl", tab.id))?;
        self.send_command(
            ws,
            "DOM.focus",
            json!({ "backendNodeId": backend_dom_id }),
        )
        .await?;
        self.send_command(ws, "Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    async fn node_center(&self, ws_url: &str, backend_dom_id: i64) -> Result<(f64, f64)> {
        let box_res = self
            .send_command(
                ws_url,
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
        let _ = Rect::default();
        Ok((xs, ys))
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

    async fn send_command(&self, ws_url: &str, method: &str, params: Value) -> Result<Value> {
        let (mut socket, _) = connect_async(ws_url)
            .await
            .with_context(|| format!("failed to connect CDP WebSocket {ws_url}"))?;
        let id = 1_u64;
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        socket
            .send(Message::Text(payload.to_string().into()))
            .await
            .context("failed to send CDP command")?;

        let timeout = Duration::from_millis(self.cfg.request_timeout_ms.max(1000));
        let result = tokio::time::timeout(timeout, async {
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
        .with_context(|| format!("CDP command {method} timed out"))??;

        let _ = socket.close(None).await;
        Ok(result)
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
