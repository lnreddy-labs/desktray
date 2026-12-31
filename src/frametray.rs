//! Optional visual companion client for FrameTray (`http://127.0.0.1:4830`).
//!
//! Mirrors FrameTray's own `voxtray.rs` client pattern: degrades gracefully when FrameTray
//! is offline so desktop actions continue uninterrupted.

use serde_json::{json, Value};
use std::time::Duration;

use crate::config::FrameTrayConfig;

#[derive(Debug, Clone)]
pub struct CaptureSummary {
    pub frame_id: Option<String>,
    pub dhash: Option<String>,
}

#[derive(Clone)]
pub struct FrameTrayClient {
    cfg: FrameTrayConfig,
    http: reqwest::Client,
}

impl FrameTrayClient {
    pub fn new(cfg: FrameTrayConfig) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(600))
            .timeout(Duration::from_millis(2500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { cfg, http }
    }

    pub fn base_url(&self) -> &str {
        &self.cfg.base_url
    }

    pub fn verify_enabled(&self) -> bool {
        self.cfg.enabled && self.cfg.verify_after_action
    }

    pub async fn is_reachable(&self) -> bool {
        if !self.cfg.enabled {
            return false;
        }
        let url = format!("{}/api/v1/health", self.cfg.base_url.trim_end_matches('/'));
        let mut req = self.http.get(url);
        if let Some(ref key) = self.cfg.api_key {
            req = req.bearer_auth(key);
        }
        req.send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// Ask FrameTray for a quick screenshot snapshot for visual verification (`POST /api/v1/capture`).
    /// Returns `None` if FrameTray is disabled or unreachable.
    pub async fn capture_verification_frame(&self, _label: &str) -> Option<CaptureSummary> {
        if !self.verify_enabled() {
            return None;
        }
        let url = format!("{}/api/v1/capture", self.cfg.base_url.trim_end_matches('/'));
        let mut req = self.http.post(url).json(&json!({
            "save_to_session": false,
            "include_base64": false,
        }));
        if let Some(ref key) = self.cfg.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: Value = resp.json().await.ok()?;
        let frame_id = body
            .get("file_path")
            .or_else(|| body.get("session_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let dhash = body.get("dhash").and_then(Value::as_str).map(str::to_string);
        Some(CaptureSummary { frame_id, dhash })
    }
}
