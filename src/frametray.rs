//! Optional visual companion client for FrameTray (`http://127.0.0.1:4830`).
//!
//! Matches FrameTray's exact `CaptureDto` schema (`POST /api/v1/capture` where
//! `save_to_session` is `Option<Uuid>`, NOT a boolean) and degrades gracefully
//! when FrameTray is offline so desktop actions continue uninterrupted.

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
            .connect_timeout(Duration::from_millis(800))
            .timeout(Duration::from_millis(5000))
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
    /// Returns `None` if FrameTray is disabled, unreachable, or returns an error.
    pub async fn capture_verification_frame(&self, label: &str) -> Option<CaptureSummary> {
        if !self.verify_enabled() {
            return None;
        }
        let url = format!("{}/api/v1/capture", self.cfg.base_url.trim_end_matches('/'));
        // Note: omit `save_to_session` (FrameTray expects `Option<Uuid>`, not `bool`).
        let mut req = self.http.post(&url).json(&json!({
            "include_base64": false,
        }));
        if let Some(ref key) = self.cfg.api_key {
            req = req.bearer_auth(key);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("FrameTray capture ({label}) unreachable at {url}: {e}");
                return None;
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let err_body = resp.text().await.unwrap_or_default();
            tracing::warn!("FrameTray capture ({label}) returned {status}: {err_body}");
            return None;
        }
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("FrameTray capture ({label}) returned invalid JSON: {e}");
                return None;
            }
        };
        let frame_id = body
            .get("file_path")
            .or_else(|| body.get("session_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let dhash = body.get("dhash").and_then(Value::as_str).map(str::to_string);
        Some(CaptureSummary { frame_id, dhash })
    }
}
