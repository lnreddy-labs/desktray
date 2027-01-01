use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::models::{BackendKind, SafetyMode, VisualPolicy};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub backend: BackendConfig,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub cdp: CdpConfig,
    #[serde(default)]
    pub frametray: FrameTrayConfig,
    #[serde(default)]
    pub execution: ExecutionConfig,
    #[serde(default)]
    pub storage: StorageConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub auth_token: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            auth_token: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendConfig {
    #[serde(default)]
    pub kind: BackendKind,
    #[serde(default = "default_kill_switch_hotkey")]
    pub kill_switch_hotkey: String,
    #[serde(default = "default_max_ax_nodes")]
    pub max_ax_nodes: usize,
    #[serde(default = "default_max_ax_depth")]
    pub max_ax_depth: usize,
    #[serde(default = "default_verify_delay_ms")]
    pub verify_delay_ms: u64,
    #[serde(default = "default_ref_ttl_secs")]
    pub ref_ttl_secs: u64,
    #[serde(default = "default_snapshot_cache_ttl_ms")]
    pub snapshot_cache_ttl_ms: u64,
    #[serde(default = "default_true")]
    pub enable_uia_events: bool,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            kind: BackendKind::Auto,
            kill_switch_hotkey: default_kill_switch_hotkey(),
            max_ax_nodes: default_max_ax_nodes(),
            max_ax_depth: default_max_ax_depth(),
            verify_delay_ms: default_verify_delay_ms(),
            ref_ttl_secs: default_ref_ttl_secs(),
            snapshot_cache_ttl_ms: default_snapshot_cache_ttl_ms(),
            enable_uia_events: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default)]
    pub mode: SafetyMode,
    #[serde(default = "default_approval_ttl_secs")]
    pub approval_ttl_secs: u64,
    #[serde(default = "default_allowed_apps")]
    pub allowed_apps: Vec<String>,
    #[serde(default = "default_blocked_apps")]
    pub blocked_apps: Vec<String>,
    #[serde(default = "default_risky_labels")]
    pub risky_labels: Vec<String>,
    #[serde(default = "default_true")]
    pub allow_raw_input: bool,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            mode: SafetyMode::Confirm,
            approval_ttl_secs: default_approval_ttl_secs(),
            allowed_apps: default_allowed_apps(),
            blocked_apps: default_blocked_apps(),
            risky_labels: default_risky_labels(),
            allow_raw_input: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    #[serde(default)]
    pub chrome_path: Option<String>,
    #[serde(default)]
    pub user_data_dir: Option<PathBuf>,
    #[serde(default = "default_cdp_timeout_ms")]
    pub request_timeout_ms: u64,
    #[serde(default = "default_cdp_pool_idle_secs")]
    pub pool_idle_timeout_secs: u64,
    #[serde(default = "default_cdp_tab_cache_ms")]
    pub tab_cache_ttl_ms: u64,
}

impl Default for CdpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            host: default_host(),
            port: default_cdp_port(),
            chrome_path: None,
            user_data_dir: None,
            request_timeout_ms: default_cdp_timeout_ms(),
            pool_idle_timeout_secs: default_cdp_pool_idle_secs(),
            tab_cache_ttl_ms: default_cdp_tab_cache_ms(),
        }
    }
}

impl CdpConfig {
    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameTrayConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_frametray_url")]
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    /// Legacy single-action toggle. Prefer `visual_policy` (`on_failure`, `checkpoints`, `never`, `every_action`).
    #[serde(default)]
    pub verify_after_action: bool,
    /// Explicit visual inspection policy controlling when optional FrameTray captures run.
    #[serde(default)]
    pub visual_policy: VisualPolicy,
}

impl Default for FrameTrayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: default_frametray_url(),
            api_key: None,
            verify_after_action: false,
            visual_policy: VisualPolicy::OnFailure,
        }
    }
}

impl FrameTrayConfig {
    /// Resolve the effective visual policy, honoring legacy `verify_after_action = true` when set.
    pub fn effective_visual_policy(&self) -> VisualPolicy {
        if !self.enabled {
            return VisualPolicy::Never;
        }
        if self.verify_after_action && self.visual_policy == VisualPolicy::OnFailure {
            VisualPolicy::EveryAction
        } else {
            self.visual_policy
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionConfig {
    #[serde(default = "default_plan_timeout_ms")]
    pub default_plan_timeout_ms: u64,
    #[serde(default = "default_step_timeout_ms")]
    pub default_step_timeout_ms: u64,
    #[serde(default = "default_max_plan_steps")]
    pub max_plan_steps: usize,
    #[serde(default = "default_retry_attempts")]
    pub default_retry_attempts: u32,
    #[serde(default = "default_retry_delay_ms")]
    pub retry_delay_ms: u64,
    #[serde(default = "default_true")]
    pub guard_foreground: bool,
    #[serde(default = "default_max_stored_executions")]
    pub max_stored_executions: usize,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            default_plan_timeout_ms: default_plan_timeout_ms(),
            default_step_timeout_ms: default_step_timeout_ms(),
            max_plan_steps: default_max_plan_steps(),
            default_retry_attempts: default_retry_attempts(),
            retry_delay_ms: default_retry_delay_ms(),
            guard_foreground: true,
            max_stored_executions: default_max_stored_executions(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    #[serde(default)]
    pub db_path: Option<PathBuf>,
    #[serde(default = "default_retention_days")]
    pub audit_retention_days: u32,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            db_path: None,
            audit_retention_days: default_retention_days(),
        }
    }
}

impl AppConfig {
    pub fn project_dirs() -> Option<ProjectDirs> {
        ProjectDirs::from("io", "lnreddy-labs", "desktray")
    }

    pub fn default_config_path() -> PathBuf {
        Self::project_dirs()
            .map(|d| d.config_dir().join("config.toml"))
            .unwrap_or_else(|| PathBuf::from("desktray.toml"))
    }

    pub fn resolved_db_path(&self) -> PathBuf {
        if let Some(ref path) = self.storage.db_path {
            return path.clone();
        }
        Self::project_dirs()
            .map(|d| d.data_local_dir().join("desktray.db"))
            .unwrap_or_else(|| PathBuf::from("desktray.db"))
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.server.host, self.server.port)
    }

    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut cfg = if let Some(p) = path {
            let content = std::fs::read_to_string(p)
                .with_context(|| format!("failed to read config file {}", p.display()))?;
            toml::from_str::<Self>(&content)
                .with_context(|| format!("failed to parse TOML config {}", p.display()))?
        } else {
            let default_path = Self::default_config_path();
            if default_path.exists() {
                let content = std::fs::read_to_string(&default_path).with_context(|| {
                    format!("failed to read config file {}", default_path.display())
                })?;
                toml::from_str::<Self>(&content).with_context(|| {
                    format!("failed to parse TOML config {}", default_path.display())
                })?
            } else {
                Self::default()
            }
        };

        cfg.apply_env_overrides();
        Ok(cfg)
    }

    pub fn write_example(dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let body = include_str!("../config.example.toml");
        std::fs::write(dest, body)
            .with_context(|| format!("failed to write config to {}", dest.display()))?;
        Ok(())
    }

    fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("DESKTRAY_HOST") {
            if !v.trim().is_empty() {
                self.server.host = v;
            }
        }
        if let Ok(v) = std::env::var("DESKTRAY_PORT") {
            if let Ok(p) = v.parse::<u16>() {
                self.server.port = p;
            }
        }
        if let Ok(v) = std::env::var("DESKTRAY_AUTH_TOKEN") {
            self.server.auth_token = if v.trim().is_empty() { None } else { Some(v) };
        }
        if let Ok(v) = std::env::var("DESKTRAY_BACKEND") {
            if let Ok(kind) = v.parse::<BackendKind>() {
                self.backend.kind = kind;
            }
        }
        if let Ok(v) = std::env::var("DESKTRAY_SAFETY_MODE") {
            if let Ok(mode) = v.parse::<SafetyMode>() {
                self.policy.mode = mode;
            }
        }
        if let Ok(v) = std::env::var("DESKTRAY_CDP_PORT") {
            if let Ok(p) = v.parse::<u16>() {
                self.cdp.port = p;
            }
        }
        if let Ok(v) = std::env::var("DESKTRAY_FRAMETRAY_URL") {
            if !v.trim().is_empty() {
                self.frametray.base_url = v;
            }
        }
        if let Ok(v) = std::env::var("DESKTRAY_VISUAL_POLICY") {
            if let Ok(pol) = v.parse::<VisualPolicy>() {
                self.frametray.visual_policy = pol;
            }
        }
        if let Ok(v) = std::env::var("DESKTRAY_DB_PATH") {
            if !v.trim().is_empty() {
                self.storage.db_path = Some(PathBuf::from(v));
            }
        }
    }
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    4831
}

fn default_cdp_port() -> u16 {
    9222
}

fn default_cdp_timeout_ms() -> u64 {
    5000
}

fn default_cdp_pool_idle_secs() -> u64 {
    60
}

fn default_cdp_tab_cache_ms() -> u64 {
    1000
}

fn default_frametray_url() -> String {
    "http://127.0.0.1:4830".to_string()
}

fn default_kill_switch_hotkey() -> String {
    "Ctrl+Shift+F12".to_string()
}

fn default_max_ax_nodes() -> usize {
    200
}

fn default_max_ax_depth() -> usize {
    12
}

fn default_verify_delay_ms() -> u64 {
    120
}

fn default_ref_ttl_secs() -> u64 {
    60
}

fn default_snapshot_cache_ttl_ms() -> u64 {
    1500
}

fn default_plan_timeout_ms() -> u64 {
    60_000
}

fn default_step_timeout_ms() -> u64 {
    10_000
}

fn default_max_plan_steps() -> usize {
    100
}

fn default_retry_attempts() -> u32 {
    2
}

fn default_retry_delay_ms() -> u64 {
    120
}

fn default_max_stored_executions() -> usize {
    200
}

fn default_approval_ttl_secs() -> u64 {
    120
}

fn default_retention_days() -> u32 {
    30
}

fn default_true() -> bool {
    true
}

fn default_allowed_apps() -> Vec<String> {
    [
        "chrome",
        "msedge",
        "notepad",
        "calc",
        "explorer",
        "outlook",
        "olk",
        "code",
        "wt",
        "WindowsTerminal",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn default_blocked_apps() -> Vec<String> {
    ["regedit", "diskpart", "format", "bcdedit"]
        .into_iter()
        .map(String::from)
        .collect()
}

fn default_risky_labels() -> Vec<String> {
    [
        "send",
        "delete",
        "remove",
        "pay",
        "purchase",
        "buy",
        "submit",
        "transfer",
        "confirm",
        "uninstall",
        "reset",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}
