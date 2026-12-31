use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::Utc;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use crate::models::{ActionKind, AxNode, AxSnapshot, Rect, RefScope, WindowInfo};
use crate::platform::{compute_tree_hash, DesktopBackend};

struct MockState {
    windows: Vec<WindowInfo>,
    active_window_id: String,
    nodes_by_window: std::collections::HashMap<String, Vec<AxNode>>,
    launched_apps: Vec<(String, Vec<String>)>,
    opened_urls: Vec<String>,
}

/// Deterministic cross-platform mock backend simulating Outlook, Chrome, and Notepad.
/// Lets DeskTray compile, run, and pass full integration tests on Linux/macOS/CI.
#[derive(Clone)]
pub struct MockBackend {
    state: Arc<Mutex<MockState>>,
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

        let mut nodes_by_window = std::collections::HashMap::new();
        nodes_by_window.insert(
            "1001".into(),
            vec![
                AxNode {
                    ref_id: "@e1".into(),
                    scope: RefScope::Desktop,
                    role: "Button".into(),
                    name: "New Mail".into(),
                    value: None,
                    automation_id: Some("new_mail_btn".into()),
                    enabled: true,
                    focused: false,
                    interactive: true,
                    depth: 0,
                    bounds: Some(Rect {
                        x: 60,
                        y: 90,
                        width: 120,
                        height: 36,
                    }),
                    backend_id: Some("mock-1001-1".into()),
                },
                AxNode {
                    ref_id: "@e2".into(),
                    scope: RefScope::Desktop,
                    role: "Edit".into(),
                    name: "To".into(),
                    value: Some(String::new()),
                    automation_id: Some("mail_to".into()),
                    enabled: true,
                    focused: false,
                    interactive: true,
                    depth: 0,
                    bounds: Some(Rect {
                        x: 240,
                        y: 160,
                        width: 520,
                        height: 32,
                    }),
                    backend_id: Some("mock-1001-2".into()),
                },
                AxNode {
                    ref_id: "@e3".into(),
                    scope: RefScope::Desktop,
                    role: "Edit".into(),
                    name: "Subject".into(),
                    value: Some(String::new()),
                    automation_id: Some("mail_subject".into()),
                    enabled: true,
                    focused: false,
                    interactive: true,
                    depth: 0,
                    bounds: Some(Rect {
                        x: 240,
                        y: 205,
                        width: 520,
                        height: 32,
                    }),
                    backend_id: Some("mock-1001-3".into()),
                },
                AxNode {
                    ref_id: "@e4".into(),
                    scope: RefScope::Desktop,
                    role: "Document".into(),
                    name: "Message Body".into(),
                    value: Some(String::new()),
                    automation_id: Some("mail_body".into()),
                    enabled: true,
                    focused: false,
                    interactive: true,
                    depth: 0,
                    bounds: Some(Rect {
                        x: 240,
                        y: 260,
                        width: 820,
                        height: 380,
                    }),
                    backend_id: Some("mock-1001-4".into()),
                },
                AxNode {
                    ref_id: "@e5".into(),
                    scope: RefScope::Desktop,
                    role: "Button".into(),
                    name: "Send".into(),
                    value: None,
                    automation_id: Some("mail_send_btn".into()),
                    enabled: true,
                    focused: false,
                    interactive: true,
                    depth: 0,
                    bounds: Some(Rect {
                        x: 240,
                        y: 660,
                        width: 96,
                        height: 36,
                    }),
                    backend_id: Some("mock-1001-5".into()),
                },
            ],
        );
        nodes_by_window.insert(
            "1002".into(),
            vec![
                AxNode {
                    ref_id: "@e1".into(),
                    scope: RefScope::Desktop,
                    role: "Edit".into(),
                    name: "Address and search bar".into(),
                    value: Some("https://github.com/lnreddy-labs".into()),
                    automation_id: Some("omnibox".into()),
                    enabled: true,
                    focused: true,
                    interactive: true,
                    depth: 0,
                    bounds: Some(Rect {
                        x: 180,
                        y: 96,
                        width: 780,
                        height: 32,
                    }),
                    backend_id: Some("mock-1002-1".into()),
                },
                AxNode {
                    ref_id: "@e2".into(),
                    scope: RefScope::Desktop,
                    role: "Button".into(),
                    name: "New Tab".into(),
                    value: None,
                    automation_id: Some("new_tab_btn".into()),
                    enabled: true,
                    focused: false,
                    interactive: true,
                    depth: 0,
                    bounds: Some(Rect {
                        x: 340,
                        y: 66,
                        width: 28,
                        height: 28,
                    }),
                    backend_id: Some("mock-1002-2".into()),
                },
            ],
        );

        Self {
            state: Arc::new(Mutex::new(MockState {
                windows,
                active_window_id: "1001".into(),
                nodes_by_window,
                launched_apps: Vec::new(),
                opened_urls: Vec::new(),
            })),
        }
    }

    pub fn launched_apps(&self) -> Vec<(String, Vec<String>)> {
        self.state.lock().unwrap().launched_apps.clone()
    }

    pub fn opened_urls(&self) -> Vec<String> {
        self.state.lock().unwrap().opened_urls.clone()
    }
}

#[async_trait]
impl DesktopBackend for MockBackend {
    fn name(&self) -> &'static str {
        "mock"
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
        Ok(())
    }

    async fn act_on_node(
        &self,
        action: ActionKind,
        node: &AxNode,
        text: Option<&str>,
        _delta_y: Option<i32>,
    ) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        let active = guard.active_window_id.clone();
        if let Some(nodes) = guard.nodes_by_window.get_mut(&active) {
            if let Some(target) = nodes
                .iter_mut()
                .find(|n| n.backend_id == node.backend_id || n.ref_id == node.ref_id)
            {
                match action {
                    ActionKind::TypeText | ActionKind::SetValue => {
                        let incoming = text.unwrap_or_default();
                        if action == ActionKind::SetValue {
                            target.value = Some(incoming.to_string());
                        } else {
                            let mut cur = target.value.clone().unwrap_or_default();
                            cur.push_str(incoming);
                            target.value = Some(cur);
                        }
                        target.focused = true;
                    }
                    ActionKind::Focus => {
                        target.focused = true;
                    }
                    ActionKind::Click | ActionKind::DoubleClick | ActionKind::Invoke => {
                        target.focused = true;
                        if target.name.eq_ignore_ascii_case("Send") {
                            for field in nodes.iter_mut() {
                                if field.role == "Edit" || field.role == "Document" {
                                    field.value = Some(String::new());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    async fn click_point(&self, _x: i32, _y: i32, _action: ActionKind) -> Result<()> {
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        let active = guard.active_window_id.clone();
        if let Some(nodes) = guard.nodes_by_window.get_mut(&active) {
            if let Some(target) = nodes.iter_mut().find(|n| n.focused) {
                let mut cur = target.value.clone().unwrap_or_default();
                cur.push_str(text);
                target.value = Some(cur);
            }
        }
        Ok(())
    }

    async fn press_keys(&self, _keys: &str) -> Result<()> {
        Ok(())
    }

    async fn scroll(&self, _delta_y: i32) -> Result<()> {
        Ok(())
    }

    async fn open_app(&self, app: &str, args: &[String]) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        guard.launched_apps.push((app.to_string(), args.to_vec()));
        let next_idx = guard.windows.len();
        let new_id = (1000 + next_idx + 1).to_string();
        for w in &mut guard.windows {
            w.is_foreground = false;
        }
        guard.windows.push(WindowInfo {
            id: new_id.clone(),
            title: app.to_string(),
            process_name: format!("{app}.exe"),
            pid: 6000 + next_idx as u32,
            class_name: "MockAppWindow".into(),
            is_foreground: true,
            is_minimized: false,
            bounds: Rect {
                x: 100,
                y: 100,
                width: 900,
                height: 600,
            },
        });
        guard.nodes_by_window.insert(new_id.clone(), vec![]);
        guard.active_window_id = new_id;
        Ok(())
    }

    async fn open_url(&self, url: &str) -> Result<()> {
        let mut guard = self.state.lock().unwrap();
        guard.opened_urls.push(url.to_string());
        if let Some(nodes) = guard.nodes_by_window.get_mut("1002") {
            if let Some(omnibox) = nodes.iter_mut().find(|n| n.automation_id.as_deref() == Some("omnibox")) {
                omnibox.value = Some(url.to_string());
            }
        }
        Ok(())
    }
}
