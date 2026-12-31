use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;

/// Which platform automation backend to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    #[default]
    Auto,
    Windows,
    Mock,
}

impl FromStr for BackendKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "windows" | "win32" | "uia" => Ok(Self::Windows),
            "mock" | "test" => Ok(Self::Mock),
            other => Err(format!("unknown backend kind: {other}")),
        }
    }
}

/// Hard local safety mode enforced by DeskTray regardless of what an upstream agent asks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyMode {
    /// Read-only inspection; all mutating desktop/browser actions are denied.
    Observe,
    /// Safe actions run immediately; risky labels/actions pause for approval.
    #[default]
    Confirm,
    /// Allowlisted actions execute without prompting (hard-blocked items still denied).
    Execute,
}

impl fmt::Display for SafetyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Observe => write!(f, "observe"),
            Self::Confirm => write!(f, "confirm"),
            Self::Execute => write!(f, "execute"),
        }
    }
}

impl FromStr for SafetyMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "observe" | "readonly" | "read_only" => Ok(Self::Observe),
            "confirm" | "recommend" | "ask" => Ok(Self::Confirm),
            "execute" | "auto" | "full" => Ok(Self::Execute),
            other => Err(format!("unknown safety mode: {other}")),
        }
    }
}

/// Current live daemon state (also reflected by the system tray icon badge).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonActivity {
    Idle,
    Acting,
    WaitingApproval,
    Halted,
}

/// Screen bounding rectangle in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn center(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }
}

/// Top-level OS window summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    /// Stable handle/ID string (decimal HWND on Windows, synthetic ID on mock).
    pub id: String,
    pub title: String,
    pub process_name: String,
    pub pid: u32,
    pub class_name: String,
    pub is_foreground: bool,
    pub is_minimized: bool,
    pub bounds: Rect,
}

/// Origin of an accessibility node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefScope {
    /// Native OS UIA3 node (`@e1`, `@e2`, ...)
    Desktop,
    /// Chrome DevTools Protocol AX node (`@w1`, `@w2`, ...)
    Browser,
}

/// Single node inside a compressed, ref-indexed accessibility action graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxNode {
    /// Short stable handle within the latest snapshot (e.g. "@e4" or "@w12").
    pub ref_id: String,
    pub scope: RefScope,
    /// Normalized role (e.g. "Button", "Edit", "Link", "MenuItem", "Document").
    pub role: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub interactive: bool,
    pub depth: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    /// Backend-specific locator (e.g. CDP backendDOMNodeId or UIA runtime ID).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_id: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Compressed accessibility snapshot for a window or browser tab.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxSnapshot {
    pub snapshot_id: String,
    pub scope: RefScope,
    pub target_id: String,
    pub title: String,
    pub captured_at: DateTime<Utc>,
    /// Short SHA-256 fingerprint of the normalized tree for instant diff checks.
    pub tree_hash: String,
    pub truncated: bool,
    pub nodes: Vec<AxNode>,
}

impl AxSnapshot {
    /// Render the snapshot into a compact, LLM-friendly action graph text block.
    /// Typically 10x smaller than raw DOM HTML or base64 screenshots.
    pub fn to_compact_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "[{} | {} | hash:{}]\n",
            self.title,
            self.target_id,
            &self.tree_hash[..self.tree_hash.len().min(8)]
        ));
        for node in &self.nodes {
            let indent = "  ".repeat(node.depth.min(6));
            let val = node
                .value
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| {
                    let clipped: String = v.chars().take(60).collect();
                    format!(" = \"{}\"", clipped.replace('\n', " "))
                })
                .unwrap_or_default();
            let mut flags = Vec::new();
            if !node.enabled {
                flags.push("disabled");
            }
            if node.focused {
                flags.push("focused");
            }
            let flag_str = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(","))
            };
            let label = node.name.replace('\n', " ");
            let label: String = label.chars().take(80).collect();
            out.push_str(&format!(
                "{}{} {}(\"{}\"){}{}\n",
                indent, node.ref_id, node.role, label, val, flag_str
            ));
        }
        if self.truncated {
            out.push_str("... (truncated)\n");
        }
        out
    }
}

/// Supported actions against a ref-indexed element (`@eN` / `@wN`) or raw desktop input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Click,
    DoubleClick,
    RightClick,
    TypeText,
    SetValue,
    Focus,
    Invoke,
    PressKeys,
    Scroll,
    ClickPoint,
    OpenApp,
    OpenUrl,
    FocusWindow,
    CloseWindow,
    BrowserNavigate,
    BrowserClick,
    BrowserType,
}

impl ActionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::DoubleClick => "double_click",
            Self::RightClick => "right_click",
            Self::TypeText => "type_text",
            Self::SetValue => "set_value",
            Self::Focus => "focus",
            Self::Invoke => "invoke",
            Self::PressKeys => "press_keys",
            Self::Scroll => "scroll",
            Self::ClickPoint => "click_point",
            Self::OpenApp => "open_app",
            Self::OpenUrl => "open_url",
            Self::FocusWindow => "focus_window",
            Self::CloseWindow => "close_window",
            Self::BrowserNavigate => "browser_navigate",
            Self::BrowserClick => "browser_click",
            Self::BrowserType => "browser_type",
        }
    }

    pub fn is_mutating(&self) -> bool {
        true
    }
}

impl std::str::FromStr for ActionKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "click" => Ok(Self::Click),
            "double_click" => Ok(Self::DoubleClick),
            "right_click" => Ok(Self::RightClick),
            "type_text" | "type" => Ok(Self::TypeText),
            "set_value" => Ok(Self::SetValue),
            "focus" => Ok(Self::Focus),
            "invoke" => Ok(Self::Invoke),
            "press_keys" | "keys" => Ok(Self::PressKeys),
            "scroll" => Ok(Self::Scroll),
            "click_point" => Ok(Self::ClickPoint),
            "open_app" => Ok(Self::OpenApp),
            "open_url" => Ok(Self::OpenUrl),
            "focus_window" => Ok(Self::FocusWindow),
            "close_window" => Ok(Self::CloseWindow),
            "browser_navigate" => Ok(Self::BrowserNavigate),
            "browser_click" => Ok(Self::BrowserClick),
            "browser_type" => Ok(Self::BrowserType),
            other => Err(format!("unknown action kind: {other}")),
        }
    }
}

/// Incoming request to perform a desktop or browser action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionRequest {
    pub action: ActionKind,
    #[serde(default)]
    pub target_ref: Option<String>,
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub delta_y: Option<i32>,
    #[serde(default)]
    pub dry_run: bool,
    /// Optional caller-supplied reason shown on approval prompts & audit logs.
    #[serde(default)]
    pub reason: Option<String>,
    /// Skip FrameTray post-action capture check for this call.
    #[serde(default)]
    pub skip_verify: bool,
    /// Internal marker set when executing an already-approved pending action.
    #[serde(default)]
    pub approved_id: Option<String>,
}

/// Verification metadata returned after an action runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationInfo {
    pub tree_changed: Option<bool>,
    pub pre_tree_hash: Option<String>,
    pub post_tree_hash: Option<String>,
    pub frametray_reachable: bool,
    pub pre_frame_id: Option<String>,
    pub post_frame_id: Option<String>,
    pub visual_changed: Option<bool>,
}

/// Outcome status of an action execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Executed,
    DryRun,
    WaitingApproval,
    Denied,
    Aborted,
    Failed,
}

impl fmt::Display for ActionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Executed => write!(f, "executed"),
            Self::DryRun => write!(f, "dry_run"),
            Self::WaitingApproval => write!(f, "waiting_approval"),
            Self::Denied => write!(f, "denied"),
            Self::Aborted => write!(f, "aborted"),
            Self::Failed => write!(f, "failed"),
        }
    }
}

/// Result returned by DeskTray for every action call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionResult {
    pub audit_id: String,
    pub status: ActionStatus,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Status of a queued human-in-the-loop approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
}

impl fmt::Display for ApprovalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Approved => write!(f, "approved"),
            Self::Rejected => write!(f, "rejected"),
            Self::Expired => write!(f, "expired"),
        }
    }
}

impl FromStr for ApprovalStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "expired" => Ok(Self::Expired),
            other => Err(format!("unknown approval status: {other}")),
        }
    }
}

/// Persisted approval gate item created when policy requires confirmation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub status: ApprovalStatus,
    pub summary: String,
    pub risk_reason: String,
    pub request: ActionRequest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_note: Option<String>,
}

/// Persisted audit record for every inspected/attempted desktop or browser action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditRecord {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub action: String,
    pub target: String,
    pub status: String,
    pub summary: String,
    pub request_json: String,
    pub response_json: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frametray_frame_id: Option<String>,
}

/// Chrome browser tab metadata discovered via raw CDP (`/json/list`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserTab {
    pub id: String,
    pub title: String,
    pub url: String,
    #[serde(rename = "type")]
    pub tab_type: String,
    #[serde(default)]
    pub ws_url: Option<String>,
}

/// Persisted HMAC-signed webhook subscription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookRecord {
    pub id: String,
    pub url: String,
    pub secret: String,
    pub events: Vec<String>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
}

/// Live status payload returned by `/api/v1/status` and `desktray_status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub backend: String,
    pub activity: DaemonActivity,
    pub safety_mode: SafetyMode,
    pub halted: bool,
    pub pending_approvals: usize,
    pub cached_desktop_refs: usize,
    pub cached_browser_refs: usize,
    pub cdp_reachable: bool,
    pub cdp_url: String,
    pub frametray_reachable: bool,
    pub frametray_url: String,
    pub listen_url: String,
    pub uptime_secs: u64,
}

/// Event broadcast over SSE, WebSocket, webhooks, MCP resource updates, and system tray.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonEvent {
    ActivityChanged {
        activity: DaemonActivity,
        at: DateTime<Utc>,
    },
    SafetyModeChanged {
        mode: SafetyMode,
        at: DateTime<Utc>,
    },
    ActionExecuted {
        audit_id: String,
        action: String,
        status: ActionStatus,
        summary: String,
        at: DateTime<Utc>,
    },
    ApprovalRequested {
        approval: Box<ApprovalRecord>,
    },
    ApprovalDecided {
        id: String,
        status: ApprovalStatus,
        at: DateTime<Utc>,
    },
    KillSwitchTriggered {
        reason: String,
        at: DateTime<Utc>,
    },
    KillSwitchReset {
        at: DateTime<Utc>,
    },
}

impl DaemonEvent {
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::ActivityChanged { .. } => "activity.changed",
            Self::SafetyModeChanged { .. } => "safety.mode_changed",
            Self::ActionExecuted { .. } => "action.executed",
            Self::ApprovalRequested { .. } => "approval.requested",
            Self::ApprovalDecided { .. } => "approval.decided",
            Self::KillSwitchTriggered { .. } => "kill_switch.triggered",
            Self::KillSwitchReset { .. } => "kill_switch.reset",
        }
    }
}
