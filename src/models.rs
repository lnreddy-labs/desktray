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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// Native UIA ClassName (cached in batch UIA3 property requests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    /// Whether the element is currently offscreen (`UIA_IsOffscreenPropertyId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_offscreen: Option<bool>,
    /// Owning process ID (`UIA_ProcessIdPropertyId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Owning top-level window ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    /// Supported UIA3 control patterns (e.g. "Invoke", "Value", "Text", "Toggle", "ExpandCollapse", "SelectionItem", "Scroll", "Window").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_patterns: Vec<String>,
    /// Optional semantic toggle state (for CheckBox / ToggleButton).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_toggled: Option<bool>,
    /// Optional semantic expand/collapse state (for ComboBox / TreeItem / Menu).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_expanded: Option<bool>,
    /// Optional semantic selection state (for TabItem / ListItem / RadioButton).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_selected: Option<bool>,
}

fn default_true() -> bool {
    true
}

/// Granularity mode for UI accessibility snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotMode {
    /// Complete window accessibility tree (subject to max_nodes/max_depth).
    #[default]
    Full,
    /// Targeted subtree rooted at a specified element/ref/selector.
    Subtree,
    /// Only the currently focused control and its immediate context.
    Focused,
    /// Detailed properties for a single targeted element.
    Element,
    /// Incremental refresh returning cached snapshot if unchanged or fresh delta.
    Incremental,
}

/// Selector for locating UI elements without requiring a prior full-tree dump.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ElementSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
}

impl ElementSelector {
    pub fn is_empty(&self) -> bool {
        self.ref_id.is_none()
            && self.role.is_none()
            && self.name.is_none()
            && self.name_contains.is_none()
            && self.automation_id.is_none()
            && self.class_name.is_none()
    }

    pub fn matches(&self, node: &AxNode) -> bool {
        if let Some(ref rid) = self.ref_id {
            if !node.ref_id.eq_ignore_ascii_case(rid) {
                return false;
            }
        }
        if let Some(ref role) = self.role {
            if !node.role.eq_ignore_ascii_case(role) {
                return false;
            }
        }
        if let Some(ref name) = self.name {
            if !node.name.eq_ignore_ascii_case(name) {
                return false;
            }
        }
        if let Some(ref sub) = self.name_contains {
            if !node
                .name
                .to_ascii_lowercase()
                .contains(&sub.to_ascii_lowercase())
            {
                return false;
            }
        }
        if let Some(ref aid) = self.automation_id {
            match node.automation_id.as_deref() {
                Some(n_aid) if n_aid.eq_ignore_ascii_case(aid) => {}
                _ => return false,
            }
        }
        if let Some(ref cls) = self.class_name {
            match node.class_name.as_deref() {
                Some(n_cls) if n_cls.eq_ignore_ascii_case(cls) => {}
                _ => return false,
            }
        }
        true
    }
}

/// Request parameters for targeted or incremental accessibility snapshots.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotRequest {
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub mode: SnapshotMode,
    #[serde(default)]
    pub root_ref: Option<String>,
    #[serde(default)]
    pub selector: Option<ElementSelector>,
    #[serde(default)]
    pub max_nodes: Option<usize>,
    #[serde(default)]
    pub max_depth: Option<usize>,
    #[serde(default)]
    pub force_refresh: bool,
    #[serde(default)]
    pub include_offscreen: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    #[serde(default)]
    pub scope_mode: SnapshotMode,
    #[serde(default)]
    pub from_cache: bool,
    #[serde(default)]
    pub uia_calls: usize,
    #[serde(default)]
    pub duration_ms: u64,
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
            if node.is_offscreen == Some(true) {
                flags.push("offscreen");
            }
            if node.is_toggled == Some(true) {
                flags.push("checked");
            }
            if node.is_expanded == Some(true) {
                flags.push("expanded");
            }
            if node.is_selected == Some(true) {
                flags.push("selected");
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

/// Adaptive execution strategy tier selected for an operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTier {
    /// Tier 1: Native UIA3 control patterns, Win32 APIs, application APIs, or Chrome CDP.
    #[default]
    NativeSemantic,
    /// Tier 2: Direct keyboard shortcuts, focus-aware SendInput, or cached coordinate input.
    DirectInput,
    /// Tier 3: Visual fallback when UIA/CDP controls are unavailable, custom-rendered, or ambiguous.
    VisualFallback,
}

impl fmt::Display for ExecutionTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NativeSemantic => write!(f, "tier1_native_semantic"),
            Self::DirectInput => write!(f, "tier2_direct_input"),
            Self::VisualFallback => write!(f, "tier3_visual_fallback"),
        }
    }
}

/// Telemetry record describing which strategy tier and mechanism executed an action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyRecord {
    pub tier: ExecutionTier,
    pub mechanism: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks_attempted: Vec<String>,
}

/// Explicit visual inspection policy controlling when optional visual verification runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualPolicy {
    /// Never trigger visual captures automatically (default for high-speed deterministic execution).
    Never,
    /// Capture diagnostic visual context only when an action or verification fails (default for plans).
    #[default]
    OnFailure,
    /// Capture visual verification only at explicit checkpoint steps (plus failures).
    Checkpoints,
    /// Legacy mode: capture pre/post visual verification frames around every action.
    EveryAction,
}

impl FromStr for VisualPolicy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "never" | "off" | "none" => Ok(Self::Never),
            "on_failure" | "failure" | "diagnostic" => Ok(Self::OnFailure),
            "checkpoints" | "checkpoint" => Ok(Self::Checkpoints),
            "every_action" | "always" => Ok(Self::EveryAction),
            other => Err(format!("unknown visual policy: {other}")),
        }
    }
}

/// Classification of action risk for safety gating and batch pre-validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionRiskLevel {
    ReadOnly,
    Low,
    Medium,
    High,
    Blocked,
}

/// Discovered automation capabilities for a window/application.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplicationCapabilities {
    pub window_id: String,
    pub title: String,
    pub process_name: String,
    pub pid: u32,
    pub class_name: String,
    pub mechanisms: Vec<String>,
    pub cdp_available: bool,
    pub supported_patterns: Vec<String>,
    pub interactive_control_count: usize,
    pub total_control_count: usize,
    pub recommended_tier: ExecutionTier,
}

/// Supported actions against a ref-indexed element (`@eN` / `@wN`) or raw desktop input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Click,
    DoubleClick,
    RightClick,
    #[serde(alias = "write_text", alias = "type")]
    TypeText,
    SetValue,
    Focus,
    Invoke,
    #[serde(alias = "keys", alias = "hotkey")]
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
    // --- Generic high-level & semantic UIA3 / CDP operations ---
    #[serde(alias = "ensure_application_open")]
    EnsureAppOpen,
    #[serde(alias = "read_document", alias = "read_active_document")]
    ReadContent,
    Toggle,
    Expand,
    Collapse,
    Select,
    Wait,
    BrowserNewTab,
    BrowserCloseTab,
    BrowserCloseOtherTabs,
    BrowserActivateTab,
    BrowserBookmark,
    BrowserReadPage,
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
            Self::EnsureAppOpen => "ensure_app_open",
            Self::ReadContent => "read_content",
            Self::Toggle => "toggle",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Select => "select",
            Self::Wait => "wait",
            Self::BrowserNewTab => "browser_new_tab",
            Self::BrowserCloseTab => "browser_close_tab",
            Self::BrowserCloseOtherTabs => "browser_close_other_tabs",
            Self::BrowserActivateTab => "browser_activate_tab",
            Self::BrowserBookmark => "browser_bookmark",
            Self::BrowserReadPage => "browser_read_page",
        }
    }

    pub fn is_mutating(&self) -> bool {
        !matches!(self, Self::ReadContent | Self::Wait | Self::BrowserReadPage)
    }

    /// Whether an action is idempotent enough to be safely retried on transient failures.
    pub fn is_safe_to_retry(&self) -> bool {
        matches!(
            self,
            Self::Focus
                | Self::FocusWindow
                | Self::EnsureAppOpen
                | Self::SetValue
                | Self::ReadContent
                | Self::Expand
                | Self::Collapse
                | Self::Select
                | Self::Wait
                | Self::BrowserNavigate
                | Self::BrowserActivateTab
                | Self::BrowserReadPage
        )
    }

    /// Whether an action can close state, trigger arbitrary OS shortcuts, or click raw coordinates.
    pub fn is_potentially_destructive(&self) -> bool {
        matches!(
            self,
            Self::CloseWindow
                | Self::BrowserCloseTab
                | Self::BrowserCloseOtherTabs
                | Self::ClickPoint
                | Self::PressKeys
        )
    }
}

impl std::str::FromStr for ActionKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "click" => Ok(Self::Click),
            "double_click" => Ok(Self::DoubleClick),
            "right_click" => Ok(Self::RightClick),
            "type_text" | "type" | "write_text" => Ok(Self::TypeText),
            "set_value" => Ok(Self::SetValue),
            "focus" => Ok(Self::Focus),
            "invoke" => Ok(Self::Invoke),
            "press_keys" | "keys" | "hotkey" => Ok(Self::PressKeys),
            "scroll" => Ok(Self::Scroll),
            "click_point" => Ok(Self::ClickPoint),
            "open_app" => Ok(Self::OpenApp),
            "open_url" => Ok(Self::OpenUrl),
            "focus_window" => Ok(Self::FocusWindow),
            "close_window" => Ok(Self::CloseWindow),
            "browser_navigate" => Ok(Self::BrowserNavigate),
            "browser_click" => Ok(Self::BrowserClick),
            "browser_type" => Ok(Self::BrowserType),
            "ensure_app_open" | "ensure_application_open" => Ok(Self::EnsureAppOpen),
            "read_content" | "read_document" | "read_active_document" => Ok(Self::ReadContent),
            "toggle" => Ok(Self::Toggle),
            "expand" => Ok(Self::Expand),
            "collapse" => Ok(Self::Collapse),
            "select" => Ok(Self::Select),
            "wait" => Ok(Self::Wait),
            "browser_new_tab" => Ok(Self::BrowserNewTab),
            "browser_close_tab" => Ok(Self::BrowserCloseTab),
            "browser_close_other_tabs" => Ok(Self::BrowserCloseOtherTabs),
            "browser_activate_tab" => Ok(Self::BrowserActivateTab),
            "browser_bookmark" => Ok(Self::BrowserBookmark),
            "browser_read_page" => Ok(Self::BrowserReadPage),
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
    /// Skip post-action verification check for this call.
    #[serde(default)]
    pub skip_verify: bool,
    /// Internal marker set when executing an already-approved pending action.
    #[serde(default)]
    pub approved_id: Option<String>,
    /// Optional automation session ID for persistent element reference isolation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional semantic selector (role, name, automation_id) for resolving controls without a prior full snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<ElementSelector>,
    /// Optional per-action timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Optional expected foreground application/process name to guard against focus drift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_app: Option<String>,
}

impl ActionRequest {
    /// Construct a minimal `ActionRequest` with all optional fields defaulted.
    pub fn simple(action: ActionKind) -> Self {
        Self {
            action,
            target_ref: None,
            window_id: None,
            tab_id: None,
            text: None,
            app: None,
            url: None,
            args: vec![],
            x: None,
            y: None,
            delta_y: None,
            dry_run: false,
            reason: None,
            skip_verify: false,
            approved_id: None,
            session_id: None,
            selector: None,
            timeout_ms: None,
            expected_app: None,
        }
    }
}

/// Outcome of an individual local postcondition check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostconditionResult {
    pub check: String,
    pub passed: bool,
    pub mechanism: String,
    pub detail: String,
    pub duration_ms: u64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<PostconditionResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<StrategyRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_ok: Option<bool>,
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
    #[serde(default)]
    pub active_sessions: usize,
    #[serde(default)]
    pub active_executions: usize,
    #[serde(default)]
    pub visual_policy: VisualPolicy,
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
    PlanStarted {
        execution_id: String,
        session_id: String,
        step_count: usize,
        at: DateTime<Utc>,
    },
    PlanStepCompleted {
        execution_id: String,
        step_id: String,
        action: String,
        status: ActionStatus,
        tier: ExecutionTier,
        duration_ms: u64,
        at: DateTime<Utc>,
    },
    PlanCompleted {
        execution_id: String,
        succeeded: usize,
        failed: usize,
        skipped: usize,
        duration_ms: u64,
        at: DateTime<Utc>,
    },
    PlanCancelled {
        execution_id: String,
        reason: String,
        at: DateTime<Utc>,
    },
    CacheInvalidated {
        scope: String,
        reason: String,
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
            Self::PlanStarted { .. } => "plan.started",
            Self::PlanStepCompleted { .. } => "plan.step_completed",
            Self::PlanCompleted { .. } => "plan.completed",
            Self::PlanCancelled { .. } => "plan.cancelled",
            Self::CacheInvalidated { .. } => "cache.invalidated",
        }
    }
}
