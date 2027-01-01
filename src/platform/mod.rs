pub mod mock;
#[cfg(windows)]
pub mod windows;

use anyhow::Result;
use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::config::BackendConfig;
use crate::models::{
    ActionKind, ApplicationCapabilities, AxNode, AxSnapshot, BackendKind, ExecutionTier,
    SnapshotMode, SnapshotRequest, StrategyRecord, WindowInfo,
};
use crate::session::{ElementLocatorHint, UiChangeEvent};

/// Compute a deterministic SHA-256 hex digest for a list of normalized AX nodes.
pub fn compute_tree_hash(nodes: &[AxNode]) -> String {
    let mut hasher = Sha256::new();
    for n in nodes {
        hasher.update(n.ref_id.as_bytes());
        hasher.update(b"|");
        hasher.update(n.role.as_bytes());
        hasher.update(b"|");
        hasher.update(n.name.as_bytes());
        hasher.update(b"|");
        if let Some(ref v) = n.value {
            hasher.update(v.as_bytes());
        }
        if let Some(t) = n.is_toggled {
            hasher.update(if t { b"|t1" } else { b"|t0" });
        }
        if let Some(e) = n.is_expanded {
            hasher.update(if e { b"|e1" } else { b"|e0" });
        }
        if let Some(s) = n.is_selected {
            hasher.update(if s { b"|s1" } else { b"|s0" });
        }
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

/// Platform-agnostic desktop automation interface (mirrors FrameTray's `CaptureBackend`).
#[async_trait]
pub trait DesktopBackend: Send + Sync {
    fn name(&self) -> &'static str;

    /// List visible top-level windows.
    async fn list_windows(&self) -> Result<Vec<WindowInfo>>;

    /// Extract a compressed, ref-indexed accessibility snapshot (`@e1..@eN`).
    async fn capture_ax_tree(
        &self,
        window_id: Option<&str>,
        max_nodes: usize,
        max_depth: usize,
    ) -> Result<AxSnapshot>;

    /// Capture a targeted, focused, element-level, or incremental snapshot.
    async fn capture_snapshot(
        &self,
        req: &SnapshotRequest,
        default_max_nodes: usize,
        default_max_depth: usize,
    ) -> Result<AxSnapshot> {
        let max_nodes = req.max_nodes.unwrap_or(default_max_nodes);
        let max_depth = req.max_depth.unwrap_or(default_max_depth);
        let mut snap = self
            .capture_ax_tree(req.window_id.as_deref(), max_nodes, max_depth)
            .await?;
        snap.scope_mode = req.mode;
        match req.mode {
            SnapshotMode::Full | SnapshotMode::Incremental => {}
            SnapshotMode::Focused => {
                snap.nodes.retain(|n| n.focused);
                snap.tree_hash = compute_tree_hash(&snap.nodes);
            }
            SnapshotMode::Element | SnapshotMode::Subtree => {
                if let Some(ref sel) = req.selector {
                    snap.nodes.retain(|n| sel.matches(n));
                    if let Some(idx) = sel.index {
                        snap.nodes = snap.nodes.into_iter().skip(idx).take(1).collect();
                    }
                    snap.tree_hash = compute_tree_hash(&snap.nodes);
                } else if let Some(ref root_ref) = req.root_ref {
                    snap.nodes
                        .retain(|n| n.ref_id.eq_ignore_ascii_case(root_ref));
                    snap.tree_hash = compute_tree_hash(&snap.nodes);
                }
            }
        }
        Ok(snap)
    }

    /// Focus / bring a window to the foreground.
    async fn focus_window(&self, window_id: &str) -> Result<()>;

    /// Politely ask a window to close (`WM_CLOSE`).
    async fn close_window(&self, window_id: &str) -> Result<()>;

    /// Execute an action against a resolved accessibility node (legacy interface).
    async fn act_on_node(
        &self,
        action: ActionKind,
        node: &AxNode,
        text: Option<&str>,
        delta_y: Option<i32>,
    ) -> Result<()>;

    /// Execute an action preferring Tier 1 semantic control patterns, recording strategy telemetry.
    async fn act_on_node_semantic(
        &self,
        action: ActionKind,
        node: &AxNode,
        text: Option<&str>,
        delta_y: Option<i32>,
    ) -> Result<StrategyRecord> {
        self.act_on_node(action, node, text, delta_y).await?;
        Ok(StrategyRecord {
            tier: ExecutionTier::NativeSemantic,
            mechanism: format!("{}:{}", self.name(), action.as_str()),
            reason: "executed via platform desktop backend".into(),
            fallbacks_attempted: vec![],
        })
    }

    /// Read text/value content from a specific node or the active document/focused control of a window.
    async fn read_content(
        &self,
        node: Option<&AxNode>,
        window_id: Option<&str>,
    ) -> Result<String> {
        if let Some(n) = node {
            if let Some(ref v) = n.value {
                return Ok(v.clone());
            }
            return Ok(n.name.clone());
        }
        let snap = self.capture_ax_tree(window_id, 200, 12).await?;
        if let Some(doc) = snap
            .nodes
            .iter()
            .find(|n| n.role.eq_ignore_ascii_case("Document") || (n.focused && n.value.is_some()))
        {
            return Ok(doc.value.clone().unwrap_or_else(|| doc.name.clone()));
        }
        if let Some(edit) = snap
            .nodes
            .iter()
            .find(|n| n.role.eq_ignore_ascii_case("Edit") && n.value.is_some())
        {
            return Ok(edit.value.clone().unwrap_or_default());
        }
        Ok(String::new())
    }

    /// Reacquire a potentially stale element using its locator hint (RuntimeId -> AutomationId -> role+name).
    async fn reacquire_node(&self, hint: &ElementLocatorHint) -> Result<Option<AxNode>> {
        let snap = self
            .capture_ax_tree(hint.window_id.as_deref(), 200, 12)
            .await?;
        // 1. Exact RuntimeId / backend_id match.
        if let Some(ref rid) = hint.runtime_id {
            if let Some(found) = snap
                .nodes
                .iter()
                .find(|n| n.backend_id.as_deref() == Some(rid.as_str()))
            {
                return Ok(Some(found.clone()));
            }
        }
        // 2. AutomationId + role match.
        if let Some(ref aid) = hint.automation_id {
            if let Some(found) = snap.nodes.iter().find(|n| {
                n.automation_id
                    .as_deref()
                    .map(|a| a.eq_ignore_ascii_case(aid))
                    .unwrap_or(false)
                    && n.role.eq_ignore_ascii_case(&hint.role)
            }) {
                return Ok(Some(found.clone()));
            }
        }
        // 3. Role + Name match.
        if let Some(found) = snap.nodes.iter().find(|n| {
            n.role.eq_ignore_ascii_case(&hint.role) && n.name.eq_ignore_ascii_case(&hint.name)
        }) {
            return Ok(Some(found.clone()));
        }
        Ok(None)
    }

    /// Inspect application ownership, available mechanisms, and supported UIA3 patterns.
    async fn inspect_capabilities(
        &self,
        window_id: Option<&str>,
        cdp_available: bool,
    ) -> Result<ApplicationCapabilities> {
        let windows = self.list_windows().await?;
        let win = match window_id {
            Some(id) => windows.iter().find(|w| w.id == id).cloned(),
            None => windows
                .iter()
                .find(|w| w.is_foreground)
                .cloned()
                .or_else(|| windows.first().cloned()),
        }
        .ok_or_else(|| anyhow::anyhow!("target window not found"))?;

        let snap = self.capture_ax_tree(Some(&win.id), 200, 12).await?;
        let mut patterns: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut interactive_count = 0usize;
        for n in &snap.nodes {
            if n.interactive {
                interactive_count += 1;
            }
            for p in &n.supported_patterns {
                patterns.insert(p.clone());
            }
        }
        let is_browser_proc = {
            let p = win.process_name.to_ascii_lowercase();
            p.contains("chrome") || p.contains("msedge") || p.contains("brave")
        };
        let mut mechanisms = vec!["win32".to_string(), "keyboard_mouse".to_string()];
        if interactive_count > 0 || !patterns.is_empty() {
            mechanisms.insert(0, "uia3".to_string());
        }
        if is_browser_proc && cdp_available {
            mechanisms.insert(0, "cdp".to_string());
        }
        let recommended_tier = if (is_browser_proc && cdp_available)
            || interactive_count > 0
            || !patterns.is_empty()
        {
            ExecutionTier::NativeSemantic
        } else if !snap.nodes.is_empty() {
            ExecutionTier::DirectInput
        } else {
            ExecutionTier::VisualFallback
        };

        Ok(ApplicationCapabilities {
            window_id: win.id,
            title: win.title,
            process_name: win.process_name,
            pid: win.pid,
            class_name: win.class_name,
            mechanisms,
            cdp_available: is_browser_proc && cdp_available,
            supported_patterns: patterns.into_iter().collect(),
            interactive_control_count: interactive_count,
            total_control_count: snap.nodes.len(),
            recommended_tier,
        })
    }

    /// Return the currently focused foreground window, if any.
    async fn get_foreground_window(&self) -> Result<Option<WindowInfo>> {
        let wins = self.list_windows().await?;
        Ok(wins.into_iter().find(|w| w.is_foreground))
    }

    /// Find visible windows matching an application process name or window title substring.
    async fn find_windows_by_app(&self, app_or_title: &str) -> Result<Vec<WindowInfo>> {
        let needle = app_or_title
            .trim()
            .to_ascii_lowercase()
            .trim_end_matches(".exe")
            .to_string();
        let wins = self.list_windows().await?;
        Ok(wins
            .into_iter()
            .filter(|w| {
                let proc_norm = w
                    .process_name
                    .to_ascii_lowercase()
                    .trim_end_matches(".exe")
                    .to_string();
                let title_norm = w.title.to_ascii_lowercase();
                proc_norm == needle
                    || proc_norm.contains(&needle)
                    || title_norm.contains(&needle)
                    || w.id == app_or_title
            })
            .collect())
    }

    /// Optional broadcast stream of OS UI automation events for cache invalidation.
    fn subscribe_ui_events(&self) -> Option<tokio::sync::broadcast::Receiver<UiChangeEvent>> {
        None
    }

    /// Total UIA cross-process / tree calls performed since backend startup (for diagnostics & benchmarks).
    fn uia_call_count(&self) -> u64 {
        0
    }

    /// Click at absolute screen coordinates (`SendInput`).
    async fn click_point(&self, x: i32, y: i32, action: ActionKind) -> Result<()>;

    /// Type text into the currently focused element.
    async fn type_text(&self, text: &str) -> Result<()>;

    /// Send a key chord such as `"ctrl+l"`, `"enter"`, `"alt+tab"`, `"ctrl+shift+t"`.
    async fn press_keys(&self, keys: &str) -> Result<()>;

    /// Scroll vertically (positive = up, negative = down).
    async fn scroll(&self, delta_y: i32) -> Result<()>;

    /// Launch a desktop app or executable.
    async fn open_app(&self, app: &str, args: &[String]) -> Result<()>;

    /// Open a URL with the default browser (or configured handler).
    async fn open_url(&self, url: &str) -> Result<()>;
}

/// Select the best available backend for the current OS and configuration.
pub fn create_backend(cfg: &BackendConfig) -> Result<Box<dyn DesktopBackend>> {
    match cfg.kind {
        BackendKind::Mock => Ok(Box::new(mock::MockBackend::new())),
        BackendKind::Windows => {
            #[cfg(windows)]
            {
                Ok(Box::new(windows::WindowsBackend::new(cfg.enable_uia_events)?))
            }
            #[cfg(not(windows))]
            {
                anyhow::bail!("backend 'windows' requires a Windows host; use 'mock' or 'auto'")
            }
        }
        BackendKind::Auto => {
            #[cfg(windows)]
            {
                Ok(Box::new(windows::WindowsBackend::new(cfg.enable_uia_events)?))
            }
            #[cfg(not(windows))]
            {
                Ok(Box::new(mock::MockBackend::new()))
            }
        }
    }
}
