pub mod mock;
#[cfg(windows)]
pub mod windows;

use anyhow::Result;
use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::config::BackendConfig;
use crate::models::{ActionKind, AxNode, AxSnapshot, BackendKind, WindowInfo};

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

    /// Focus / bring a window to the foreground.
    async fn focus_window(&self, window_id: &str) -> Result<()>;

    /// Politely ask a window to close (`WM_CLOSE`).
    async fn close_window(&self, window_id: &str) -> Result<()>;

    /// Execute an action against a resolved accessibility node.
    async fn act_on_node(
        &self,
        action: ActionKind,
        node: &AxNode,
        text: Option<&str>,
        delta_y: Option<i32>,
    ) -> Result<()>;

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
                Ok(Box::new(windows::WindowsBackend::new()?))
            }
            #[cfg(not(windows))]
            {
                anyhow::bail!("backend 'windows' requires a Windows host; use 'mock' or 'auto'")
            }
        }
        BackendKind::Auto => {
            #[cfg(windows)]
            {
                Ok(Box::new(windows::WindowsBackend::new()?))
            }
            #[cfg(not(windows))]
            {
                Ok(Box::new(mock::MockBackend::new()))
            }
        }
    }
}
