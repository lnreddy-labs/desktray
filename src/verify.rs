//! Local postcondition verification & deterministic recovery checkpoints.
//!
//! Verifies outcomes using the cheapest reliable OS/UIA3/CDP/filesystem mechanism
//! with ZERO LLM calls, and clearly distinguishes action execution success from
//! postcondition verification success.

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Instant;

use crate::cdp::CdpClient;
use crate::models::{ElementSelector, PostconditionResult, SnapshotMode, SnapshotRequest};
use crate::platform::DesktopBackend;

/// Local verifiable precondition or postcondition predicate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Postcondition {
    WindowExists {
        #[serde(default)]
        app_or_title: Option<String>,
        #[serde(default)]
        window_id: Option<String>,
    },
    WindowClosed {
        #[serde(default)]
        window_id: Option<String>,
        #[serde(default)]
        app_or_title: Option<String>,
    },
    WindowFocused {
        #[serde(default)]
        app_or_title: Option<String>,
        #[serde(default)]
        window_id: Option<String>,
    },
    ControlExists {
        #[serde(flatten)]
        selector: ElementSelector,
        #[serde(default)]
        window_id: Option<String>,
    },
    ControlValueEquals {
        #[serde(flatten)]
        selector: ElementSelector,
        expected: String,
        #[serde(default)]
        window_id: Option<String>,
    },
    ControlValueContains {
        #[serde(flatten)]
        selector: ElementSelector,
        substring: String,
        #[serde(default)]
        window_id: Option<String>,
    },
    DocumentContains {
        expected: String,
        #[serde(default)]
        window_id: Option<String>,
    },
    DocumentEquals {
        expected: String,
        #[serde(default)]
        window_id: Option<String>,
    },
    BrowserUrlContains {
        substring: String,
        #[serde(default)]
        tab_id: Option<String>,
    },
    BrowserUrlEquals {
        expected: String,
        #[serde(default)]
        tab_id: Option<String>,
    },
    BrowserTabCount {
        #[serde(default)]
        min: Option<usize>,
        #[serde(default)]
        max: Option<usize>,
        #[serde(default)]
        exact: Option<usize>,
    },
    FileExists {
        path: String,
        #[serde(default)]
        min_bytes: Option<u64>,
    },
    ElementState {
        #[serde(flatten)]
        selector: ElementSelector,
        #[serde(default)]
        window_id: Option<String>,
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        focused: Option<bool>,
        #[serde(default)]
        toggled: Option<bool>,
        #[serde(default)]
        expanded: Option<bool>,
        #[serde(default)]
        selected: Option<bool>,
    },
    TreeChanged,
}

/// Captured desktop/browser state checkpoint used for local deterministic recovery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryCheckpoint {
    pub label: String,
    pub window_id: Option<String>,
    pub process_name: Option<String>,
    pub window_title: Option<String>,
    pub browser_tab_id: Option<String>,
}

/// Summary of running a set of local postconditions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationReport {
    pub all_passed: bool,
    pub passed_count: usize,
    pub failed_count: usize,
    pub total_duration_ms: u64,
    pub results: Vec<PostconditionResult>,
}

/// Capture a lightweight checkpoint of the active window/tab before a step or plan.
pub async fn capture_checkpoint(
    backend: &dyn DesktopBackend,
    label: impl Into<String>,
    browser_tab_id: Option<String>,
) -> RecoveryCheckpoint {
    let fg = backend.get_foreground_window().await.ok().flatten();
    RecoveryCheckpoint {
        label: label.into(),
        window_id: fg.as_ref().map(|w| w.id.clone()),
        process_name: fg.as_ref().map(|w| w.process_name.clone()),
        window_title: fg.as_ref().map(|w| w.title.clone()),
        browser_tab_id,
    }
}

/// Restore focus to a previously captured checkpoint window (deterministic recovery).
pub async fn restore_checkpoint(
    backend: &dyn DesktopBackend,
    cdp: &CdpClient,
    checkpoint: &RecoveryCheckpoint,
) -> bool {
    let mut recovered = false;
    if let Some(ref wid) = checkpoint.window_id {
        if backend.focus_window(wid).await.is_ok() {
            recovered = true;
        }
    }
    if let Some(ref tid) = checkpoint.browser_tab_id {
        if cdp.is_enabled() && cdp.activate_tab(tid).await.is_ok() {
            recovered = true;
        }
    }
    recovered
}

/// Evaluate a slice of postconditions locally using the cheapest reliable check per predicate.
pub async fn evaluate_postconditions(
    backend: &dyn DesktopBackend,
    cdp: &CdpClient,
    checks: &[Postcondition],
    default_window_id: Option<&str>,
    default_tab_id: Option<&str>,
    pre_tree_hash: Option<&str>,
    post_tree_hash: Option<&str>,
) -> VerificationReport {
    let start_all = Instant::now();
    let mut results = Vec::with_capacity(checks.len());
    for check in checks {
        let res = evaluate_one(
            backend,
            cdp,
            check,
            default_window_id,
            default_tab_id,
            pre_tree_hash,
            post_tree_hash,
        )
        .await;
        results.push(res);
    }
    let passed_count = results.iter().filter(|r| r.passed).count();
    let failed_count = results.len() - passed_count;
    VerificationReport {
        all_passed: failed_count == 0,
        passed_count,
        failed_count,
        total_duration_ms: start_all.elapsed().as_millis() as u64,
        results,
    }
}

async fn evaluate_one(
    backend: &dyn DesktopBackend,
    cdp: &CdpClient,
    check: &Postcondition,
    default_window_id: Option<&str>,
    default_tab_id: Option<&str>,
    pre_tree_hash: Option<&str>,
    post_tree_hash: Option<&str>,
) -> PostconditionResult {
    let start = Instant::now();
    match check {
        Postcondition::WindowExists {
            app_or_title,
            window_id,
        } => {
            let query = window_id
                .as_deref()
                .or(app_or_title.as_deref())
                .or(default_window_id)
                .unwrap_or("");
            let matches = backend.find_windows_by_app(query).await.unwrap_or_default();
            let passed = !matches.is_empty();
            PostconditionResult {
                check: format!("window_exists({query})"),
                passed,
                mechanism: "win32:EnumWindows".into(),
                detail: if passed {
                    format!("found {} matching window(s)", matches.len())
                } else {
                    format!("no visible window matching '{query}'")
                },
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }

        Postcondition::WindowClosed {
            window_id,
            app_or_title,
        } => {
            let query = window_id
                .as_deref()
                .or(app_or_title.as_deref())
                .or(default_window_id)
                .unwrap_or("");
            let matches = backend.find_windows_by_app(query).await.unwrap_or_default();
            let passed = matches.is_empty();
            PostconditionResult {
                check: format!("window_closed({query})"),
                passed,
                mechanism: "win32:EnumWindows".into(),
                detail: if passed {
                    format!("window '{query}' is no longer present")
                } else {
                    format!("window '{query}' is still open ({} match(es))", matches.len())
                },
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }

        Postcondition::WindowFocused {
            app_or_title,
            window_id,
        } => {
            let fg = backend.get_foreground_window().await.ok().flatten();
            let query = window_id
                .as_deref()
                .or(app_or_title.as_deref())
                .or(default_window_id)
                .unwrap_or("");
            let needle = query.trim().to_ascii_lowercase();
            let needle = needle.trim_end_matches(".exe");
            let passed = fg.as_ref().map(|w| {
                w.id == query
                    || w.process_name
                        .to_ascii_lowercase()
                        .trim_end_matches(".exe")
                        .contains(needle)
                    || w.title.to_ascii_lowercase().contains(needle)
            }).unwrap_or(false);
            PostconditionResult {
                check: format!("window_focused({query})"),
                passed,
                mechanism: "win32:GetForegroundWindow".into(),
                detail: match fg {
                    Some(w) if passed => format!("foreground window is '{}' ({})", w.title, w.process_name),
                    Some(w) => format!(
                        "expected '{query}' focused, but foreground is '{}' ({})",
                        w.title, w.process_name
                    ),
                    None => "no foreground window detected".into(),
                },
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }

        Postcondition::ControlExists {
            selector,
            window_id,
        } => {
            let req = SnapshotRequest {
                window_id: window_id.clone().or_else(|| default_window_id.map(String::from)),
                mode: SnapshotMode::Element,
                selector: Some(selector.clone()),
                force_refresh: true,
                ..Default::default()
            };
            let found = backend
                .capture_snapshot(&req, 64, 12)
                .await
                .map(|s| !s.nodes.is_empty())
                .unwrap_or(false);
            PostconditionResult {
                check: "control_exists".into(),
                passed: found,
                mechanism: "uia3:targeted_element_query".into(),
                detail: if found {
                    "matching control located".into()
                } else {
                    "no matching control found".into()
                },
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }

        Postcondition::ControlValueEquals {
            selector,
            expected,
            window_id,
        } => {
            let req = SnapshotRequest {
                window_id: window_id.clone().or_else(|| default_window_id.map(String::from)),
                mode: SnapshotMode::Element,
                selector: Some(selector.clone()),
                force_refresh: true,
                ..Default::default()
            };
            let actual = backend
                .capture_snapshot(&req, 32, 12)
                .await
                .ok()
                .and_then(|s| s.nodes.into_iter().next())
                .and_then(|n| n.value);
            let passed = actual.as_deref() == Some(expected.as_str());
            PostconditionResult {
                check: "control_value_equals".into(),
                passed,
                mechanism: "uia3:cached_value_check".into(),
                detail: if passed {
                    "control value matches expected".into()
                } else {
                    format!("expected {:?}, got {:?}", expected, actual)
                },
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }

        Postcondition::ControlValueContains {
            selector,
            substring,
            window_id,
        } => {
            let req = SnapshotRequest {
                window_id: window_id.clone().or_else(|| default_window_id.map(String::from)),
                mode: SnapshotMode::Element,
                selector: Some(selector.clone()),
                force_refresh: true,
                ..Default::default()
            };
            let actual = backend
                .capture_snapshot(&req, 32, 12)
                .await
                .ok()
                .and_then(|s| s.nodes.into_iter().next())
                .and_then(|n| n.value)
                .unwrap_or_default();
            let passed = actual.contains(substring.as_str());
            PostconditionResult {
                check: "control_value_contains".into(),
                passed,
                mechanism: "uia3:cached_value_check".into(),
                detail: if passed {
                    format!("control value contains '{substring}'")
                } else {
                    format!("control value '{actual}' does not contain '{substring}'")
                },
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }

        Postcondition::DocumentContains {
            expected,
            window_id,
        } => {
            let wid = window_id.as_deref().or(default_window_id);
            match backend.read_content(None, wid).await {
                Ok(content) => {
                    let passed = content.contains(expected.as_str());
                    PostconditionResult {
                        check: "document_contains".into(),
                        passed,
                        mechanism: "uia3:TextPattern/ValuePattern".into(),
                        detail: if passed {
                            format!("document contains expected text ({} chars)", content.len())
                        } else {
                            let preview: String = content.chars().take(80).collect();
                            format!("document text '{preview}' does not contain '{expected}'")
                        },
                        duration_ms: start.elapsed().as_millis() as u64,
                    }
                }
                Err(e) => PostconditionResult {
                    check: "document_contains".into(),
                    passed: false,
                    mechanism: "uia3:TextPattern/ValuePattern".into(),
                    detail: format!("failed to read document content: {e}"),
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            }
        }

        Postcondition::DocumentEquals {
            expected,
            window_id,
        } => {
            let wid = window_id.as_deref().or(default_window_id);
            match backend.read_content(None, wid).await {
                Ok(content) => {
                    let passed = content.trim() == expected.trim();
                    PostconditionResult {
                        check: "document_equals".into(),
                        passed,
                        mechanism: "uia3:TextPattern/ValuePattern".into(),
                        detail: if passed {
                            "document matches expected content exactly".into()
                        } else {
                            let preview: String = content.chars().take(80).collect();
                            format!("expected '{expected}', got '{preview}'")
                        },
                        duration_ms: start.elapsed().as_millis() as u64,
                    }
                }
                Err(e) => PostconditionResult {
                    check: "document_equals".into(),
                    passed: false,
                    mechanism: "uia3:TextPattern/ValuePattern".into(),
                    detail: format!("failed to read document content: {e}"),
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            }
        }

        Postcondition::BrowserUrlContains { substring, tab_id } => {
            let tid = tab_id.as_deref().or(default_tab_id);
            if cdp.is_enabled() {
                if let Ok(info) = cdp.get_page_info(tid).await {
                    let passed = info
                        .url
                        .to_ascii_lowercase()
                        .contains(&substring.to_ascii_lowercase());
                    return PostconditionResult {
                        check: "browser_url_contains".into(),
                        passed,
                        mechanism: "cdp:Runtime.evaluate(location.href)".into(),
                        detail: if passed {
                            format!("URL '{}' contains '{substring}'", info.url)
                        } else {
                            format!("URL '{}' does not contain '{substring}'", info.url)
                        },
                        duration_ms: start.elapsed().as_millis() as u64,
                    };
                }
            }
            // Fallback: read Chrome omnibox via UIA3.
            let chrome_wid = backend
                .find_windows_by_app("chrome")
                .await
                .ok()
                .and_then(|v| v.into_iter().next().map(|w| w.id));
            let omnibox_val = backend
                .read_content(None, chrome_wid.as_deref())
                .await
                .unwrap_or_default();
            let passed = omnibox_val
                .to_ascii_lowercase()
                .contains(&substring.to_ascii_lowercase());
            PostconditionResult {
                check: "browser_url_contains".into(),
                passed,
                mechanism: "uia3:chrome_omnibox_fallback".into(),
                detail: if passed {
                    format!("omnibox '{}' contains '{substring}'", omnibox_val)
                } else {
                    format!("omnibox '{}' does not contain '{substring}'", omnibox_val)
                },
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }

        Postcondition::BrowserUrlEquals { expected, tab_id } => {
            let tid = tab_id.as_deref().or(default_tab_id);
            if cdp.is_enabled() {
                if let Ok(info) = cdp.get_page_info(tid).await {
                    let passed = info.url.trim_end_matches('/') == expected.trim_end_matches('/');
                    return PostconditionResult {
                        check: "browser_url_equals".into(),
                        passed,
                        mechanism: "cdp:Runtime.evaluate(location.href)".into(),
                        detail: if passed {
                            format!("URL matches '{}'", info.url)
                        } else {
                            format!("expected URL '{expected}', got '{}'", info.url)
                        },
                        duration_ms: start.elapsed().as_millis() as u64,
                    };
                }
            }
            PostconditionResult {
                check: "browser_url_equals".into(),
                passed: false,
                mechanism: "cdp:unavailable".into(),
                detail: "CDP unavailable to verify exact URL".into(),
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }

        Postcondition::BrowserTabCount { min, max, exact } => {
            match cdp.list_tabs_opt(true).await {
                Ok(tabs) => {
                    let n = tabs.len();
                    let passed = exact.map(|e| n == e).unwrap_or(true)
                        && min.map(|m| n >= m).unwrap_or(true)
                        && max.map(|m| n <= m).unwrap_or(true);
                    PostconditionResult {
                        check: "browser_tab_count".into(),
                        passed,
                        mechanism: "cdp:/json/list".into(),
                        detail: format!("found {n} open browser page tab(s)"),
                        duration_ms: start.elapsed().as_millis() as u64,
                    }
                }
                Err(e) => PostconditionResult {
                    check: "browser_tab_count".into(),
                    passed: false,
                    mechanism: "cdp:/json/list".into(),
                    detail: format!("failed to list browser tabs: {e}"),
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            }
        }

        Postcondition::FileExists { path, min_bytes } => {
            let p = Path::new(path);
            match std::fs::metadata(p) {
                Ok(meta) => {
                    let len = meta.len();
                    let passed = meta.is_file() && min_bytes.map(|m| len >= m).unwrap_or(true);
                    PostconditionResult {
                        check: format!("file_exists({path})"),
                        passed,
                        mechanism: "fs:metadata".into(),
                        detail: if passed {
                            format!("file exists ({len} bytes)")
                        } else {
                            format!("file size {len} bytes did not satisfy requirement")
                        },
                        duration_ms: start.elapsed().as_millis() as u64,
                    }
                }
                Err(e) => PostconditionResult {
                    check: format!("file_exists({path})"),
                    passed: false,
                    mechanism: "fs:metadata".into(),
                    detail: format!("file not found: {e}"),
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            }
        }

        Postcondition::ElementState {
            selector,
            window_id,
            enabled,
            focused,
            toggled,
            expanded,
            selected,
        } => {
            let req = SnapshotRequest {
                window_id: window_id.clone().or_else(|| default_window_id.map(String::from)),
                mode: SnapshotMode::Element,
                selector: Some(selector.clone()),
                force_refresh: true,
                ..Default::default()
            };
            let node = backend
                .capture_snapshot(&req, 32, 12)
                .await
                .ok()
                .and_then(|s| s.nodes.into_iter().next());
            match node {
                Some(n) => {
                    let passed = enabled.map(|v| n.enabled == v).unwrap_or(true)
                        && focused.map(|v| n.focused == v).unwrap_or(true)
                        && toggled.map(|v| n.is_toggled == Some(v)).unwrap_or(true)
                        && expanded.map(|v| n.is_expanded == Some(v)).unwrap_or(true)
                        && selected.map(|v| n.is_selected == Some(v)).unwrap_or(true);
                    PostconditionResult {
                        check: "element_state".into(),
                        passed,
                        mechanism: "uia3:cached_state_check".into(),
                        detail: if passed {
                            format!("element '{}' matches expected state", n.name)
                        } else {
                            format!(
                                "state mismatch on '{}': enabled={}, focused={}, toggled={:?}, expanded={:?}, selected={:?}",
                                n.name, n.enabled, n.focused, n.is_toggled, n.is_expanded, n.is_selected
                            )
                        },
                        duration_ms: start.elapsed().as_millis() as u64,
                    }
                }
                None => PostconditionResult {
                    check: "element_state".into(),
                    passed: false,
                    mechanism: "uia3:cached_state_check".into(),
                    detail: "target element not found".into(),
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            }
        }

        Postcondition::TreeChanged => {
            let passed = match (pre_tree_hash, post_tree_hash) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            };
            PostconditionResult {
                check: "tree_changed".into(),
                passed,
                mechanism: "uia3:tree_hash_diff".into(),
                detail: if passed {
                    "accessibility tree changed after action".into()
                } else {
                    "accessibility tree hash did not change (or snapshots unavailable)".into()
                },
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }
    }
}
