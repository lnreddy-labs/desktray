use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::Utc;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::models::{
    ActionKind, AxNode, AxSnapshot, ExecutionTier, Rect, RefScope, SnapshotMode, SnapshotRequest,
    StrategyRecord, WindowInfo,
};
use crate::platform::{compute_tree_hash, DesktopBackend};
use crate::session::UiChangeEvent;

struct MockState {
    windows: Vec<WindowInfo>,
    active_window_id: String,
    nodes_by_window: HashMap<String, Vec<AxNode>>,
    launched_apps: Vec<(String, Vec<String>)>,
    opened_urls: Vec<String>,
    pressed_keys: Vec<String>,
    saved_files: HashMap<String, String>,
    next_win_num: usize,
}

#[allow(clippy::too_many_arguments)]
fn make_node(
    ref_id: &str,
    role: &str,
    name: &str,
    value: Option<&str>,
    automation_id: Option<&str>,
    bounds: Option<Rect>,
    backend_id: &str,
    window_id: &str,
    pid: u32,
    patterns: &[&str],
) -> AxNode {
    AxNode {
        ref_id: ref_id.into(),
        scope: RefScope::Desktop,
        role: role.into(),
        name: name.into(),
        value: value.map(String::from),
        automation_id: automation_id.map(String::from),
        enabled: true,
        focused: false,
        interactive: !matches!(role, "Pane" | "Group" | "Window" | "Text"),
        depth: 0,
        bounds,
        backend_id: Some(backend_id.into()),
        class_name: Some(format!("Mock{role}")),
        is_offscreen: Some(false),
        pid: Some(pid),
        window_id: Some(window_id.into()),
        supported_patterns: patterns.iter().map(|s| (*s).to_string()).collect(),
        is_toggled: if role == "CheckBox" { Some(false) } else { None },
        is_expanded: if matches!(role, "ComboBox" | "TreeItem") {
            Some(false)
        } else {
            None
        },
        is_selected: if matches!(role, "TabItem" | "ListItem" | "RadioButton") {
            Some(false)
        } else {
            None
        },
    }
}

/// Deterministic cross-platform mock backend simulating Outlook, Chrome, Notepad,
/// File Explorer, and custom-rendered low-accessibility apps.
/// Lets DeskTray compile, run, benchmark, and pass full integration tests on Linux/macOS/CI.
#[derive(Clone)]
pub struct MockBackend {
    state: Arc<Mutex<MockState>>,
    uia_calls: Arc<AtomicU64>,
    ui_events: broadcast::Sender<UiChangeEvent>,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBackend {
    pub fn new() -> Self {
        let windows = vec![
            WindowInfo {
                id: "1001".into(),
                title: "Inbox - Outlook".into(),
                process_name: "olk.exe".into(),
                pid: 4120,
                class_name: "OutlookHost".into(),
                is_foreground: true,
                is_minimized: false,
                bounds: Rect {
                    x: 40,
                    y: 40,
                    width: 1280,
                    height: 820,
                },
            },
            WindowInfo {
                id: "1002".into(),
                title: "Google Chrome".into(),
                process_name: "chrome.exe".into(),
                pid: 5140,
                class_name: "Chrome_WidgetWin_1".into(),
                is_foreground: false,
                is_minimized: false,
                bounds: Rect {
                    x: 80,
                    y: 60,
                    width: 1360,
                    height: 860,
                },
            },
        ];

        let mut nodes_by_window = HashMap::new();
        nodes_by_window.insert(
            "1001".into(),
            vec![
                make_node(
                    "@e1",
                    "Button",
                    "New Mail",
                    None,
                    Some("new_mail_btn"),
                    Some(Rect { x: 60, y: 90, width: 120, height: 36 }),
                    "mock-1001-1",
                    "1001",
                    4120,
                    &["Invoke"],
                ),
                make_node(
                    "@e2",
                    "Edit",
                    "To",
                    Some(""),
                    Some("mail_to"),
                    Some(Rect { x: 240, y: 160, width: 520, height: 32 }),
                    "mock-1001-2",
                    "1001",
                    4120,
                    &["Value", "Text"],
                ),
                make_node(
                    "@e3",
                    "Edit",
                    "Subject",
                    Some(""),
                    Some("mail_subject"),
                    Some(Rect { x: 240, y: 205, width: 520, height: 32 }),
                    "mock-1001-3",
                    "1001",
                    4120,
                    &["Value", "Text"],
                ),
                make_node(
                    "@e4",
                    "Document",
                    "Message Body",
                    Some(""),
                    Some("mail_body"),
                    Some(Rect { x: 240, y: 260, width: 820, height: 380 }),
                    "mock-1001-4",
                    "1001",
                    4120,
                    &["Value", "Text", "Scroll"],
                ),
                make_node(
                    "@e5",
                    "Button",
                    "Send",
                    None,
                    Some("mail_send_btn"),
                    Some(Rect { x: 240, y: 660, width: 96, height: 36 }),
                    "mock-1001-5",
                    "1001",
                    4120,
                    &["Invoke"],
                ),
            ],
        );

        let mut omnibox = make_node(
            "@e1",
            "Edit",
            "Address and search bar",
            Some("https://github.com/lnreddy-labs"),
            Some("omnibox"),
            Some(Rect { x: 180, y: 96, width: 780, height: 32 }),
            "mock-1002-1",
            "1002",
            5140,
            &["Value", "Text"],
        );
        omnibox.focused = true;
        nodes_by_window.insert(
            "1002".into(),
            vec![
                omnibox,
                make_node(
                    "@e2",
                    "Button",
                    "New Tab",
                    None,
                    Some("new_tab_btn"),
                    Some(Rect { x: 340, y: 66, width: 28, height: 28 }),
                    "mock-1002-2",
                    "1002",
                    5140,
                    &["Invoke"],
                ),
            ],
        );

        let (ui_events, _) = broadcast::channel(128);
        Self {
            state: Arc::new(Mutex::new(MockState {
                windows,
                active_window_id: "1001".into(),
                nodes_by_window,
                launched_apps: Vec::new(),
                opened_urls: Vec::new(),
                pressed_keys: Vec::new(),
                saved_files: HashMap::new(),
                next_win_num: 1003,
            })),
            uia_calls: Arc::new(AtomicU64::new(0)),
            ui_events,
        }
    }

    pub fn launched_apps(&self) -> Vec<(String, Vec<String>)> {
        self.state.lock().unwrap().launched_apps.clone()
    }

    pub fn opened_urls(&self) -> Vec<String> {
        self.state.lock().unwrap().opened_urls.clone()
    }

    pub fn pressed_keys(&self) -> Vec<String> {
        self.state.lock().unwrap().pressed_keys.clone()
    }

    pub fn reset_uia_call_count(&self) {
        self.uia_calls.store(0, Ordering::SeqCst);
    }

    /// Inject a custom window & controls (handy for testing unexpected states, dialogs, or custom-rendered apps).
    pub fn add_window(&self, win: WindowInfo, nodes: Vec<AxNode>) {
        let mut guard = self.state.lock().unwrap();
        let wid = win.id.clone();
        if win.is_foreground {
            for w in &mut guard.windows {
                w.is_foreground = false;
            }
            guard.active_window_id = wid.clone();
        }
        guard.windows.push(win);
        guard.nodes_by_window.insert(wid.clone(), nodes);
        let _ = self
            .ui_events
            .send(UiChangeEvent::WindowOpened { window_id: wid });
    }

    fn build_default_nodes_for_app(app: &str, wid: &str, pid: u32, args: &[String]) -> Vec<AxNode> {
        let norm = app.trim().to_ascii_lowercase();
        if norm.contains("notepad") {
            let mut tab1 = make_node(
                "@e1",
                "TabItem",
                "Untitled.txt",
                None,
                Some("tab_1"),
                Some(Rect { x: 110, y: 108, width: 140, height: 28 }),
                &format!("mock-{wid}-1"),
                wid,
                pid,
                &["SelectionItem", "Invoke"],
            );
            tab1.is_selected = Some(true);
            let mut doc = make_node(
                "@e3",
                "Document",
                "Text Editor",
                Some("Existing Notepad document content"),
                Some("RichEditD2DPT"),
                Some(Rect { x: 110, y: 145, width: 860, height: 520 }),
                &format!("mock-{wid}-3"),
                wid,
                pid,
                &["Text", "Value", "Scroll"],
            );
            doc.focused = true;
            vec![
                tab1,
                make_node(
                    "@e2",
                    "Button",
                    "Add New Tab",
                    None,
                    Some("AddButton"),
                    Some(Rect { x: 260, y: 108, width: 28, height: 28 }),
                    &format!("mock-{wid}-2"),
                    wid,
                    pid,
                    &["Invoke"],
                ),
                doc,
                make_node(
                    "@e4",
                    "Button",
                    "Save",
                    None,
                    Some("SaveButton"),
                    Some(Rect { x: 110, y: 112, width: 60, height: 24 }),
                    &format!("mock-{wid}-4"),
                    wid,
                    pid,
                    &["Invoke"],
                ),
            ]
        } else if norm.contains("explorer") {
            let initial_dir = args
                .first()
                .cloned()
                .unwrap_or_else(|| "C:\\Users\\Demo\\Documents".into());
            let mut addr = make_node(
                "@e1",
                "Edit",
                "Address",
                Some(&initial_dir),
                Some("AddressBar"),
                Some(Rect { x: 160, y: 120, width: 520, height: 28 }),
                &format!("mock-{wid}-1"),
                wid,
                pid,
                &["Value", "Text"],
            );
            addr.focused = true;
            vec![
                addr,
                make_node(
                    "@e2",
                    "Edit",
                    "Search",
                    Some(""),
                    Some("SearchBox"),
                    Some(Rect { x: 700, y: 120, width: 220, height: 28 }),
                    &format!("mock-{wid}-2"),
                    wid,
                    pid,
                    &["Value", "Text"],
                ),
                make_node(
                    "@e3",
                    "ListItem",
                    "notes.txt",
                    Some("C:\\Users\\Demo\\Documents\\notes.txt"),
                    Some("item_notes"),
                    Some(Rect { x: 220, y: 200, width: 320, height: 26 }),
                    &format!("mock-{wid}-3"),
                    wid,
                    pid,
                    &["SelectionItem", "Invoke"],
                ),
                make_node(
                    "@e4",
                    "ListItem",
                    "report.pdf",
                    Some("C:\\Users\\Demo\\Documents\\report.pdf"),
                    Some("item_report"),
                    Some(Rect { x: 220, y: 230, width: 320, height: 26 }),
                    &format!("mock-{wid}-4"),
                    wid,
                    pid,
                    &["SelectionItem", "Invoke"],
                ),
            ]
        } else if norm.contains("canvas") || norm.contains("legacy") {
            // Simulates an app exposing almost no UIA controls (forces adaptive Tier 2/3 fallback).
            vec![make_node(
                "@e1",
                "Pane",
                "CustomRenderSurface",
                None,
                None,
                Some(Rect { x: 100, y: 100, width: 800, height: 600 }),
                &format!("mock-{wid}-1"),
                wid,
                pid,
                &[],
            )]
        } else {
            vec![]
        }
    }
}

#[async_trait]
impl DesktopBackend for MockBackend {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn subscribe_ui_events(&self) -> Option<broadcast::Receiver<UiChangeEvent>> {
        Some(self.ui_events.subscribe())
    }

    fn uia_call_count(&self) -> u64 {
        self.uia_calls.load(Ordering::SeqCst)
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(self.state.lock().unwrap().windows.clone())
    }

    async fn capture_ax_tree(
        &self,
        window_id: Option<&str>,
        max_nodes: usize,
        max_depth: usize,
    ) -> Result<AxSnapshot> {
        let start = Instant::now();
        let guard = self.state.lock().unwrap();
        let target_id = window_id
            .map(str::to_string)
            .unwrap_or_else(|| guard.active_window_id.clone());
        let win = guard
            .windows
            .iter()
            .find(|w| w.id == target_id)
            .ok_or_else(|| anyhow!("mock window '{target_id}' not found"))?;
        let raw_nodes = guard
            .nodes_by_window
            .get(&target_id)
            .cloned()
            .unwrap_or_default();
        let filtered: Vec<AxNode> = raw_nodes
            .into_iter()
            .filter(|n| n.depth <= max_depth)
            .collect();
        let truncated = filtered.len() > max_nodes;
        let nodes: Vec<AxNode> = filtered.into_iter().take(max_nodes).collect();
        let calls = (nodes.len() + 1) as u64;
        self.uia_calls.fetch_add(calls, Ordering::SeqCst);
        let tree_hash = compute_tree_hash(&nodes);

        Ok(AxSnapshot {
            snapshot_id: Uuid::new_v4().to_string(),
            scope: RefScope::Desktop,
            target_id,
            title: win.title.clone(),
            captured_at: Utc::now(),
            tree_hash,
            truncated,
            nodes,
            pid: Some(win.pid),
            process_name: Some(win.process_name.clone()),
            scope_mode: SnapshotMode::Full,
            from_cache: false,
            uia_calls: calls as usize,
            duration_ms: start.elapsed().as_millis() as u64,
        })
    }

    async fn capture_snapshot(
        &self,
        req: &SnapshotRequest,
        default_max_nodes: usize,
        default_max_depth: usize,
    ) -> Result<AxSnapshot> {
        let start = Instant::now();
        let guard = self.state.lock().unwrap();
        let target_id = req
            .window_id
            .clone()
            .unwrap_or_else(|| guard.active_window_id.clone());
        let win = guard
            .windows
            .iter()
            .find(|w| w.id == target_id)
            .ok_or_else(|| anyhow!("mock window '{target_id}' not found"))?;
        let raw_nodes = guard
            .nodes_by_window
            .get(&target_id)
            .cloned()
            .unwrap_or_default();
        let max_nodes = req.max_nodes.unwrap_or(default_max_nodes);
        let max_depth = req.max_depth.unwrap_or(default_max_depth);

        let mut nodes: Vec<AxNode> = raw_nodes
            .into_iter()
            .filter(|n| n.depth <= max_depth)
            .filter(|n| req.include_offscreen || n.is_offscreen != Some(true))
            .collect();

        // Targeted modes incur fewer UIA calls than a full-tree walk.
        let calls: usize = match req.mode {
            SnapshotMode::Focused => {
                nodes.retain(|n| n.focused);
                1
            }
            SnapshotMode::Element | SnapshotMode::Subtree => {
                if let Some(ref sel) = req.selector {
                    nodes.retain(|n| sel.matches(n));
                    if let Some(idx) = sel.index {
                        nodes = nodes.into_iter().skip(idx).take(1).collect();
                    }
                } else if let Some(ref r) = req.root_ref {
                    nodes.retain(|n| n.ref_id.eq_ignore_ascii_case(r));
                }
                nodes.len().max(1)
            }
            SnapshotMode::Full | SnapshotMode::Incremental => nodes.len() + 1,
        };

        let truncated = nodes.len() > max_nodes;
        nodes.truncate(max_nodes);
        self.uia_calls.fetch_add(calls as u64, Ordering::SeqCst);
        let tree_hash = compute_tree_hash(&nodes);

        Ok(AxSnapshot {
            snapshot_id: Uuid::new_v4().to_string(),
            scope: RefScope::Desktop,
            target_id,
            title: win.title.clone(),
            captured_at: Utc::now(),
            tree_hash,
            truncated,
            nodes,
            pid: Some(win.pid),
            process_name: Some(win.process_name.clone()),
            scope_mode: req.mode,
            from_cache: false,
            uia_calls: calls,
            duration_ms: start.elapsed().as_millis() as u64,
        })
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        let mut found = false;
        for w in &mut guard.windows {
            if w.id == window_id {
                w.is_foreground = true;
                w.is_minimized = false;
                found = true;
            } else {
                w.is_foreground = false;
            }
        }
        if !found {
            return Err(anyhow!("mock window '{window_id}' not found"));
        }
        guard.active_window_id = window_id.to_string();
        let _ = self.ui_events.send(UiChangeEvent::FocusChanged {
            window_id: Some(window_id.to_string()),
        });
        Ok(())
    }

    async fn close_window(&self, window_id: &str) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        let before = guard.windows.len();
        guard.windows.retain(|w| w.id != window_id);
        if guard.windows.len() == before {
            return Err(anyhow!("mock window '{window_id}' not found"));
        }
        guard.nodes_by_window.remove(window_id);
        if guard.active_window_id == window_id {
            if let Some(first) = guard.windows.first_mut() {
                first.is_foreground = true;
                guard.active_window_id = first.id.clone();
            }
        }
        let _ = self.ui_events.send(UiChangeEvent::WindowClosed {
            window_id: window_id.to_string(),
        });
        Ok(())
    }

    async fn act_on_node(
        &self,
        action: ActionKind,
        node: &AxNode,
        text: Option<&str>,
        delta_y: Option<i32>,
    ) -> Result<()> {
        let _ = self.act_on_node_semantic(action, node, text, delta_y).await?;
        Ok(())
    }

    async fn act_on_node_semantic(
        &self,
        action: ActionKind,
        node: &AxNode,
        text: Option<&str>,
        _delta_y: Option<i32>,
    ) -> Result<StrategyRecord> {
        let (strategy_rec, launch_file) = {
            let mut guard = self.state.lock().unwrap();
            let target_win = node
                .window_id
                .clone()
                .unwrap_or_else(|| guard.active_window_id.clone());
            let win_pid = guard
                .windows
                .iter()
                .find(|w| w.id == target_win)
                .map(|w| w.pid)
                .unwrap_or(6000);
            let is_notepad = guard
                .windows
                .iter()
                .find(|w| w.id == target_win)
                .map(|w| w.process_name.to_ascii_lowercase().contains("notepad"))
                .unwrap_or(false);

            self.uia_calls.fetch_add(1, Ordering::SeqCst);

            let mut add_new_tab_clicked = false;
            let mut launch_file: Option<String> = None;
            let mut mechanism = format!("uia3:{}", action.as_str());
            let mut tier = ExecutionTier::NativeSemantic;
            let mut reason = "matched semantic control pattern".to_string();

            if let Some(nodes) = guard.nodes_by_window.get_mut(&target_win) {
                if let Some(target) = nodes.iter_mut().find(|n| {
                    (node.backend_id.is_some() && n.backend_id == node.backend_id)
                        || n.ref_id == node.ref_id
                }) {
                    let has_pat = |p: &str| {
                        target
                            .supported_patterns
                            .iter()
                            .any(|sp| sp.eq_ignore_ascii_case(p))
                    };

                    match action {
                        ActionKind::TypeText | ActionKind::SetValue => {
                            let incoming = text.unwrap_or_default();
                            if action == ActionKind::SetValue && has_pat("Value") {
                                target.value = Some(incoming.to_string());
                                mechanism = "uia3:ValuePattern.SetValue".into();
                            } else if action == ActionKind::SetValue {
                                target.value = Some(incoming.to_string());
                                tier = ExecutionTier::DirectInput;
                                mechanism = "direct_input:SendInput".into();
                                reason =
                                    "ValuePattern unavailable; fell back to direct keyboard input"
                                        .into();
                            } else {
                                let mut cur = target.value.clone().unwrap_or_default();
                                cur.push_str(incoming);
                                target.value = Some(cur);
                                mechanism = if has_pat("Value") || has_pat("Text") {
                                    "uia3:TextFocus+Insert".into()
                                } else {
                                    tier = ExecutionTier::DirectInput;
                                    "direct_input:SendInput".into()
                                };
                            }
                            target.focused = true;
                        }
                        ActionKind::Focus => {
                            target.focused = true;
                            mechanism = "uia3:SetFocus".into();
                        }
                        ActionKind::Toggle => {
                            let next = !target.is_toggled.unwrap_or(false);
                            target.is_toggled = Some(next);
                            mechanism = "uia3:TogglePattern.Toggle".into();
                        }
                        ActionKind::Expand => {
                            target.is_expanded = Some(true);
                            mechanism = "uia3:ExpandCollapsePattern.Expand".into();
                        }
                        ActionKind::Collapse => {
                            target.is_expanded = Some(false);
                            mechanism = "uia3:ExpandCollapsePattern.Collapse".into();
                        }
                        ActionKind::Select => {
                            target.is_selected = Some(true);
                            mechanism = "uia3:SelectionItemPattern.Select".into();
                        }
                        ActionKind::Click | ActionKind::DoubleClick | ActionKind::Invoke => {
                            target.focused = true;
                            if has_pat("Invoke") {
                                mechanism = "uia3:InvokePattern.Invoke".into();
                            } else if has_pat("SelectionItem") {
                                target.is_selected = Some(true);
                                mechanism = "uia3:SelectionItemPattern.Select".into();
                            } else {
                                tier = ExecutionTier::DirectInput;
                                mechanism = "direct_input:ClickBounds".into();
                                reason =
                                    "no semantic Invoke pattern; clicked cached bounds".into();
                            }
                            let target_name = target.name.clone();
                            let target_role = target.role.clone();
                            if target_name.eq_ignore_ascii_case("Send") {
                                for field in nodes.iter_mut() {
                                    if field.role == "Edit" || field.role == "Document" {
                                        field.value = Some(String::new());
                                    }
                                }
                            } else if target_name.eq_ignore_ascii_case("Add New Tab") {
                                add_new_tab_clicked = true;
                            } else if target_role == "ListItem" && action == ActionKind::DoubleClick
                            {
                                launch_file = Some(target_name);
                            }
                        }
                        _ => {}
                    }

                    // Clear focus from sibling nodes when a node gains focus.
                    let focused_backend = node.backend_id.clone();
                    let focused_ref = node.ref_id.clone();
                    for n in nodes.iter_mut() {
                        if !((focused_backend.is_some() && n.backend_id == focused_backend)
                            || n.ref_id == focused_ref)
                        {
                            n.focused = false;
                        }
                    }
                }
            }

            if add_new_tab_clicked && is_notepad {
                if let Some(nodes) = guard.nodes_by_window.get_mut(&target_win) {
                    let tab_num = nodes.iter().filter(|n| n.role == "TabItem").count() + 1;
                    let next_ref = format!("@e{}", nodes.len() + 1);
                    let mut new_tab = make_node(
                        &next_ref,
                        "TabItem",
                        &format!("Untitled {tab_num}.txt"),
                        None,
                        Some(&format!("tab_{tab_num}")),
                        Some(Rect {
                            x: 110 + (tab_num as i32 - 1) * 140,
                            y: 108,
                            width: 140,
                            height: 28,
                        }),
                        &format!("mock-{target_win}-tab-{tab_num}"),
                        &target_win,
                        win_pid,
                        &["SelectionItem", "Invoke"],
                    );
                    new_tab.is_selected = Some(true);
                    for n in nodes.iter_mut() {
                        if n.role == "TabItem" {
                            n.is_selected = Some(false);
                        }
                        if n.role == "Document" {
                            n.value = Some(String::new());
                            n.focused = true;
                        }
                    }
                    nodes.push(new_tab);
                }
            }

            let _ = self.ui_events.send(UiChangeEvent::PropertyChanged {
                window_id: Some(target_win),
                runtime_id: node.backend_id.clone(),
            });

            (
                StrategyRecord {
                    tier,
                    mechanism,
                    reason,
                    fallbacks_attempted: vec![],
                },
                launch_file,
            )
        };

        if let Some(file_title) = launch_file {
            self.open_app("notepad", &[file_title]).await?;
        }
        Ok(strategy_rec)
    }

    async fn read_content(
        &self,
        node: Option<&AxNode>,
        window_id: Option<&str>,
    ) -> Result<String> {
        self.uia_calls.fetch_add(1, Ordering::SeqCst);
        let guard = self.state.lock().unwrap();
        let target_win = window_id
            .map(str::to_string)
            .or_else(|| node.and_then(|n| n.window_id.clone()))
            .unwrap_or_else(|| guard.active_window_id.clone());
        let nodes = guard
            .nodes_by_window
            .get(&target_win)
            .ok_or_else(|| anyhow!("mock window '{target_win}' not found"))?;
        if let Some(req_node) = node {
            if let Some(live) = nodes.iter().find(|n| {
                (req_node.backend_id.is_some() && n.backend_id == req_node.backend_id)
                    || n.ref_id == req_node.ref_id
            }) {
                return Ok(live.value.clone().unwrap_or_else(|| live.name.clone()));
            }
        }
        if let Some(doc) = nodes
            .iter()
            .find(|n| n.role == "Document" || (n.focused && n.value.is_some()))
        {
            return Ok(doc.value.clone().unwrap_or_default());
        }
        if let Some(edit) = nodes.iter().find(|n| n.role == "Edit" && n.value.is_some()) {
            return Ok(edit.value.clone().unwrap_or_default());
        }
        Ok(String::new())
    }

    async fn click_point(&self, _x: i32, _y: i32, _action: ActionKind) -> Result<()> {
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        let active = guard.active_window_id.clone();
        if let Some(nodes) = guard.nodes_by_window.get_mut(&active) {
            let idx = nodes
                .iter()
                .position(|n| n.focused)
                .or_else(|| nodes.iter().position(|n| n.role == "Document" || n.role == "Edit"));
            if let Some(i) = idx {
                let target = &mut nodes[i];
                let mut cur = target.value.clone().unwrap_or_default();
                cur.push_str(text);
                target.value = Some(cur);
                target.focused = true;
            }
        }
        let _ = self.ui_events.send(UiChangeEvent::PropertyChanged {
            window_id: Some(active),
            runtime_id: None,
        });
        Ok(())
    }

    async fn press_keys(&self, keys: &str) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        guard.pressed_keys.push(keys.to_string());
        let active = guard.active_window_id.clone();
        let lower = keys.trim().to_ascii_lowercase();
        let win_info = guard.windows.iter().find(|w| w.id == active).cloned();

        if lower == "ctrl+t" {
            if let Some(w) = win_info {
                if w.process_name.to_ascii_lowercase().contains("notepad") {
                    if let Some(nodes) = guard.nodes_by_window.get_mut(&active) {
                        let tab_num = nodes.iter().filter(|n| n.role == "TabItem").count() + 1;
                        let next_ref = format!("@e{}", nodes.len() + 1);
                        let mut new_tab = make_node(
                            &next_ref,
                            "TabItem",
                            &format!("Untitled {tab_num}.txt"),
                            None,
                            Some(&format!("tab_{tab_num}")),
                            Some(Rect { x: 110 + (tab_num as i32 - 1) * 140, y: 108, width: 140, height: 28 }),
                            &format!("mock-{active}-tab-{tab_num}"),
                            &active,
                            w.pid,
                            &["SelectionItem", "Invoke"],
                        );
                        new_tab.is_selected = Some(true);
                        for n in nodes.iter_mut() {
                            if n.role == "TabItem" {
                                n.is_selected = Some(false);
                            }
                            if n.role == "Document" {
                                n.value = Some(String::new());
                                n.focused = true;
                            }
                        }
                        nodes.push(new_tab);
                    }
                }
            }
        } else if lower == "ctrl+s" {
            if let Some(nodes) = guard.nodes_by_window.get(&active) {
                let content = nodes
                    .iter()
                    .find(|n| n.role == "Document")
                    .and_then(|n| n.value.clone())
                    .unwrap_or_default();
                guard.saved_files.insert(active.clone(), content);
            }
        }

        let _ = self.ui_events.send(UiChangeEvent::StructureChanged {
            window_id: Some(active),
        });
        Ok(())
    }

    async fn scroll(&self, _delta_y: i32) -> Result<()> {
        Ok(())
    }

    async fn open_app(&self, app: &str, args: &[String]) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        guard.launched_apps.push((app.to_string(), args.to_vec()));
        let new_num = guard.next_win_num;
        guard.next_win_num += 1;
        let new_id = new_num.to_string();
        let pid = 6000 + new_num as u32;
        for w in &mut guard.windows {
            w.is_foreground = false;
        }
        let title = if let Some(first_arg) = args.first() {
            format!("{first_arg} - {app}")
        } else {
            app.to_string()
        };
        guard.windows.push(WindowInfo {
            id: new_id.clone(),
            title,
            process_name: if app.to_ascii_lowercase().ends_with(".exe") {
                app.to_string()
            } else {
                format!("{app}.exe")
            },
            pid,
            class_name: format!("MockApp_{app}"),
            is_foreground: true,
            is_minimized: false,
            bounds: Rect {
                x: 100,
                y: 100,
                width: 900,
                height: 600,
            },
        });
        let nodes = Self::build_default_nodes_for_app(app, &new_id, pid, args);
        guard.nodes_by_window.insert(new_id.clone(), nodes);
        guard.active_window_id = new_id.clone();
        let _ = self
            .ui_events
            .send(UiChangeEvent::WindowOpened { window_id: new_id });
        Ok(())
    }

    async fn open_url(&self, url: &str) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        guard.opened_urls.push(url.to_string());
        if let Some(nodes) = guard.nodes_by_window.get_mut("1002") {
            if let Some(omnibox) = nodes
                .iter_mut()
                .find(|n| n.automation_id.as_deref() == Some("omnibox"))
            {
                omnibox.value = Some(url.to_string());
            }
        }
        let _ = self.ui_events.send(UiChangeEvent::PropertyChanged {
            window_id: Some("1002".into()),
            runtime_id: Some("mock-1002-1".into()),
        });
        Ok(())
    }
}
