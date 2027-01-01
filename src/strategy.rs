//! Adaptive 3-tier execution strategy orchestrator.
//!
//! Dynamically selects the cheapest reliable automation mechanism:
//! - Tier 1 (`NativeSemantic`): UIA3 control patterns, Win32 APIs, Chrome CDP
//! - Tier 2 (`DirectInput`): Keyboard shortcuts, focus-aware input, cached bounds
//! - Tier 3 (`VisualFallback`): Triggered only when UIA/CDP cannot expose the control
//!   or lower tiers fail; records structured diagnostics so the calling agent can request
//!   visual evidence from FrameTray if needed.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::time::Duration;

use crate::cdp::CdpClient;
use crate::models::{ActionKind, ActionRequest, AxNode, ExecutionTier, RefScope, StrategyRecord};
use crate::platform::DesktopBackend;

/// Result of executing a single action through the adaptive strategy layer.
#[derive(Debug, Clone)]
pub struct StrategyOutcome {
    pub strategy: StrategyRecord,
    pub data: Option<Value>,
    pub visual_fallback_recommended: bool,
}

/// Execute an action through DeskTray's 3-tier adaptive execution strategy.
pub async fn execute_adaptive(
    backend: &dyn DesktopBackend,
    cdp: &CdpClient,
    req: &ActionRequest,
    node: Option<&AxNode>,
    tab_id: Option<&str>,
) -> Result<StrategyOutcome> {
    match req.action {
        ActionKind::Wait => {
            let ms = req.timeout_ms.unwrap_or(200).min(15_000);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "runtime:bounded_wait".into(),
                    reason: format!("waited {ms}ms deterministically"),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "waited_ms": ms })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::EnsureAppOpen => {
            let app = req
                .app
                .as_deref()
                .ok_or_else(|| anyhow!("ensure_app_open requires 'app' field"))?;
            let existing = backend.find_windows_by_app(app).await?;
            if let Some(win) = existing.first() {
                backend.focus_window(&win.id).await?;
                Ok(StrategyOutcome {
                    strategy: StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "win32:FocusExistingWindow".into(),
                        reason: format!("reused running window '{}' ({})", win.title, win.id),
                        fallbacks_attempted: vec![],
                    },
                    data: Some(json!({
                        "reused": true,
                        "window_id": win.id,
                        "title": win.title,
                        "process_name": win.process_name,
                        "pid": win.pid
                    })),
                    visual_fallback_recommended: false,
                })
            } else {
                backend.open_app(app, &req.args).await?;
                let launched = backend.find_windows_by_app(app).await.unwrap_or_default();
                let win = launched.first();
                Ok(StrategyOutcome {
                    strategy: StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "win32:ShellExecuteW".into(),
                        reason: format!("launched '{app}' because no matching window was open"),
                        fallbacks_attempted: vec![],
                    },
                    data: Some(json!({
                        "reused": false,
                        "app": app,
                        "window_id": win.map(|w| w.id.clone()),
                        "title": win.map(|w| w.title.clone()),
                        "pid": win.map(|w| w.pid)
                    })),
                    visual_fallback_recommended: false,
                })
            }
        }

        ActionKind::OpenApp => {
            let app = req
                .app
                .as_deref()
                .ok_or_else(|| anyhow!("missing 'app' field"))?;
            backend.open_app(app, &req.args).await?;
            let wins = backend.find_windows_by_app(app).await.unwrap_or_default();
            let win = wins.last();
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "win32:ShellExecuteW".into(),
                    reason: format!("launched application '{app}'"),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({
                    "app": app,
                    "window_id": win.map(|w| w.id.clone()),
                    "pid": win.map(|w| w.pid)
                })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::OpenUrl => {
            let url = req
                .url
                .as_deref()
                .ok_or_else(|| anyhow!("missing 'url' field"))?;
            backend.open_url(url).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "win32:ShellExecuteW(url)".into(),
                    reason: format!("opened URL '{url}' in default handler"),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "url": url })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::FocusWindow => {
            let wid = req
                .window_id
                .as_deref()
                .ok_or_else(|| anyhow!("missing 'window_id' field"))?;
            backend.focus_window(wid).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "win32:SetForegroundWindow".into(),
                    reason: format!("focused window '{wid}'"),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "window_id": wid })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::CloseWindow => {
            let wid = req
                .window_id
                .as_deref()
                .ok_or_else(|| anyhow!("missing 'window_id' field"))?;
            backend.close_window(wid).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "uia3:WindowPattern.Close/WM_CLOSE".into(),
                    reason: format!("closed window '{wid}' cleanly"),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "window_id": wid })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::ReadContent => {
            if let Some(n) = node {
                if n.scope == RefScope::Browser {
                    let content = cdp.read_page_content(tab_id, None).await?;
                    return Ok(StrategyOutcome {
                        strategy: StrategyRecord {
                            tier: ExecutionTier::NativeSemantic,
                            mechanism: "cdp:Runtime.evaluate(innerText)".into(),
                            reason: "read browser content directly over CDP".into(),
                            fallbacks_attempted: vec![],
                        },
                        data: Some(json!({ "content": content })),
                        visual_fallback_recommended: false,
                    });
                }
            }
            let content = backend.read_content(node, req.window_id.as_deref()).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "uia3:TextPattern/ValuePattern".into(),
                    reason: "read control/document content semantically without screenshot".into(),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "content": content })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::ClickPoint => {
            let x = req.x.ok_or_else(|| anyhow!("missing 'x' coordinate"))?;
            let y = req.y.ok_or_else(|| anyhow!("missing 'y' coordinate"))?;
            backend.click_point(x, y, ActionKind::Click).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: format!("direct_input:click_point({x},{y})"),
                    reason: "explicit coordinate click requested".into(),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "x": x, "y": y })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::PressKeys => {
            let keys = req
                .text
                .as_deref()
                .ok_or_else(|| anyhow!("missing 'text' key chord"))?;
            backend.press_keys(keys).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: format!("direct_input:press_keys({keys})"),
                    reason: "dispatched keyboard chord directly".into(),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "keys": keys })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::Scroll => {
            let dy = req.delta_y.unwrap_or(-240);
            if let Some(n) = node {
                if n.scope == RefScope::Desktop {
                    let strat = backend
                        .act_on_node_semantic(ActionKind::Scroll, n, None, Some(dy))
                        .await?;
                    return Ok(StrategyOutcome {
                        strategy: strat,
                        data: Some(json!({ "delta_y": dy })),
                        visual_fallback_recommended: false,
                    });
                }
            }
            backend.scroll(dy).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:scroll".into(),
                    reason: "dispatched mouse wheel scroll".into(),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "delta_y": dy })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::BrowserNavigate => {
            let url = req
                .url
                .as_deref()
                .ok_or_else(|| anyhow!("missing 'url' field"))?;
            if cdp.is_enabled() {
                match cdp.navigate(tab_id, url).await {
                    Ok(tab) => {
                        return Ok(StrategyOutcome {
                            strategy: StrategyRecord {
                                tier: ExecutionTier::NativeSemantic,
                                mechanism: "cdp:Page.navigate".into(),
                                reason: format!("navigated tab '{}' via pooled CDP session", tab.id),
                                fallbacks_attempted: vec![],
                            },
                            data: Some(json!({ "tab_id": tab.id, "url": url })),
                            visual_fallback_recommended: false,
                        });
                    }
                    Err(cdp_err) => {
                        // Tier 2 fallback: UIA omnibox or Ctrl+L + type + Enter when CDP is unavailable.
                        let fallback_res = browser_navigate_uia_fallback(backend, url).await;
                        match fallback_res {
                            Ok(mech) => {
                                return Ok(StrategyOutcome {
                                    strategy: StrategyRecord {
                                        tier: ExecutionTier::DirectInput,
                                        mechanism: mech,
                                        reason: "CDP unavailable; navigated via desktop browser fallback".into(),
                                        fallbacks_attempted: vec![format!("cdp:Page.navigate failed ({cdp_err})")],
                                    },
                                    data: Some(json!({ "url": url, "fallback": true })),
                                    visual_fallback_recommended: false,
                                });
                            }
                            Err(_) => return Err(cdp_err),
                        }
                    }
                }
            }
            let mech = browser_navigate_uia_fallback(backend, url).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: mech,
                    reason: "CDP disabled; navigated via UIA/keyboard fallback".into(),
                    fallbacks_attempted: vec!["cdp:disabled".into()],
                },
                data: Some(json!({ "url": url, "fallback": true })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::BrowserNewTab => {
            let url = req.url.as_deref().unwrap_or("");
            if cdp.is_enabled() {
                if let Ok(tab) = cdp.open_tab(url).await {
                    return Ok(StrategyOutcome {
                        strategy: StrategyRecord {
                            tier: ExecutionTier::NativeSemantic,
                            mechanism: "cdp:/json/new".into(),
                            reason: format!("opened browser tab '{}' via CDP", tab.id),
                            fallbacks_attempted: vec![],
                        },
                        data: Some(json!({ "tab": tab })),
                        visual_fallback_recommended: false,
                    });
                }
            }
            // Tier 2 keyboard fallback: Ctrl+T (+ navigate if url given).
            backend.press_keys("ctrl+t").await?;
            if !url.is_empty() {
                backend.type_text(url).await?;
                backend.press_keys("enter").await?;
            }
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:ctrl+t".into(),
                    reason: "CDP unavailable; opened new browser tab via keyboard shortcut".into(),
                    fallbacks_attempted: vec!["cdp:/json/new unavailable".into()],
                },
                data: Some(json!({ "url": url, "fallback": true })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::BrowserCloseTab => {
            if cdp.is_enabled() {
                if let Some(tid) = tab_id {
                    if cdp.close_tab(tid).await.is_ok() {
                        return Ok(StrategyOutcome {
                            strategy: StrategyRecord {
                                tier: ExecutionTier::NativeSemantic,
                                mechanism: "cdp:/json/close".into(),
                                reason: format!("closed tab '{tid}' directly via CDP"),
                                fallbacks_attempted: vec![],
                            },
                            data: Some(json!({ "closed_tab_id": tid })),
                            visual_fallback_recommended: false,
                        });
                    }
                }
            }
            backend.press_keys("ctrl+w").await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:ctrl+w".into(),
                    reason: "CDP unavailable or tab_id omitted; closed active tab via Ctrl+W".into(),
                    fallbacks_attempted: vec!["cdp:/json/close skipped".into()],
                },
                data: Some(json!({ "fallback": true })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::BrowserCloseOtherTabs => {
            if cdp.is_enabled() {
                match cdp.close_other_tabs(tab_id).await {
                    Ok(closed) => {
                        return Ok(StrategyOutcome {
                            strategy: StrategyRecord {
                                tier: ExecutionTier::NativeSemantic,
                                mechanism: "cdp:close_other_tabs".into(),
                                reason: format!("closed {} non-primary browser tab(s) via CDP", closed.len()),
                                fallbacks_attempted: vec![],
                            },
                            data: Some(json!({ "closed_tabs": closed, "closed_count": closed.len() })),
                            visual_fallback_recommended: false,
                        });
                    }
                    Err(e) => {
                        return Err(anyhow!("browser_close_other_tabs requires reachable CDP: {e}"));
                    }
                }
            }
            Err(anyhow!("browser_close_other_tabs requires CDP to be enabled"))
        }

        ActionKind::BrowserActivateTab => {
            let tid = tab_id.ok_or_else(|| anyhow!("browser_activate_tab requires 'tab_id'"))?;
            cdp.activate_tab(tid).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "cdp:/json/activate".into(),
                    reason: format!("activated tab '{tid}' via CDP"),
                    fallbacks_attempted: vec![],
                },
                data: Some(json!({ "tab_id": tid })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::BrowserBookmark => {
            // Focus browser window if available, then trigger Ctrl+D + Enter (standard Chromium bookmark shortcut).
            let mut info_data = json!({ "bookmarked": true });
            let mut fallbacks = Vec::new();
            if cdp.is_enabled() {
                if let Ok(info) = cdp.get_page_info(tab_id).await {
                    info_data = json!({
                        "bookmarked": true,
                        "tab_id": info.tab_id,
                        "url": info.url,
                        "title": info.title
                    });
                } else {
                    fallbacks.push("cdp:get_page_info unavailable".into());
                }
            }
            if let Ok(wins) = backend.find_windows_by_app("chrome").await {
                if let Some(w) = wins.first() {
                    let _ = backend.focus_window(&w.id).await;
                }
            }
            backend.press_keys("ctrl+d").await?;
            backend.press_keys("enter").await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:ctrl+d+enter".into(),
                    reason: "bookmarked active browser page via native Chrome shortcut".into(),
                    fallbacks_attempted: fallbacks,
                },
                data: Some(info_data),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::BrowserReadPage => {
            if cdp.is_enabled() {
                if let Ok(info) = cdp.get_page_info(tab_id).await {
                    let text = cdp
                        .read_page_content(Some(&info.tab_id), req.text.as_deref())
                        .await
                        .unwrap_or_default();
                    return Ok(StrategyOutcome {
                        strategy: StrategyRecord {
                            tier: ExecutionTier::NativeSemantic,
                            mechanism: "cdp:Runtime.evaluate(page_info+content)".into(),
                            reason: "inspected browser URL, title, and content directly over CDP".into(),
                            fallbacks_attempted: vec![],
                        },
                        data: Some(json!({
                            "tab_id": info.tab_id,
                            "url": info.url,
                            "title": info.title,
                            "ready_state": info.ready_state,
                            "content": text
                        })),
                        visual_fallback_recommended: false,
                    });
                }
            }
            // Fallback to UIA omnibox reading on Chrome window.
            let wins = backend.find_windows_by_app("chrome").await.unwrap_or_default();
            let wid = wins.first().map(|w| w.id.as_str());
            let content = backend.read_content(None, wid).await.unwrap_or_default();
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "uia3:chrome_omnibox_fallback".into(),
                    reason: "CDP unavailable; read browser address/content via UIA3".into(),
                    fallbacks_attempted: vec!["cdp:unavailable".into()],
                },
                data: Some(json!({ "url": content, "content": content, "fallback": true })),
                visual_fallback_recommended: false,
            })
        }

        ActionKind::BrowserClick => {
            let n = node.ok_or_else(|| anyhow!("browser_click requires target_ref (@wN)"))?;
            let bid = parse_backend_dom_id(n)?;
            cdp.click_node(tab_id, bid).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "cdp:click_node".into(),
                    reason: format!("clicked browser node {} via CDP", n.ref_id),
                    fallbacks_attempted: vec![],
                },
                data: None,
                visual_fallback_recommended: false,
            })
        }

        ActionKind::BrowserType => {
            let n = node.ok_or_else(|| anyhow!("browser_type requires target_ref (@wN)"))?;
            let bid = parse_backend_dom_id(n)?;
            let text = req.text.as_deref().unwrap_or_default();
            cdp.type_into_node(tab_id, bid, text, false).await?;
            Ok(StrategyOutcome {
                strategy: StrategyRecord {
                    tier: ExecutionTier::NativeSemantic,
                    mechanism: "cdp:type_into_node".into(),
                    reason: format!("typed text into browser node {} via CDP", n.ref_id),
                    fallbacks_attempted: vec![],
                },
                data: None,
                visual_fallback_recommended: false,
            })
        }

        ActionKind::Click
        | ActionKind::DoubleClick
        | ActionKind::RightClick
        | ActionKind::Invoke
        | ActionKind::Focus
        | ActionKind::Toggle
        | ActionKind::Expand
        | ActionKind::Collapse
        | ActionKind::Select => {
            let n = node.ok_or_else(|| {
                anyhow!(
                    "{} requires target_ref (@eN or @wN) or selector",
                    req.action.as_str()
                )
            })?;
            if n.scope == RefScope::Browser {
                let bid = parse_backend_dom_id(n)?;
                if req.action == ActionKind::Focus {
                    cdp.focus_node(tab_id, bid).await?;
                } else {
                    cdp.click_node_kind(tab_id, bid, req.action).await?;
                }
                Ok(StrategyOutcome {
                    strategy: StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: format!("cdp:{}", req.action.as_str()),
                        reason: format!("executed {} on browser node {} via CDP", req.action.as_str(), n.ref_id),
                        fallbacks_attempted: vec![],
                    },
                    data: None,
                    visual_fallback_recommended: false,
                })
            } else {
                // Detect custom-rendered/low-accessibility controls with no patterns and no bounds -> Tier 3 recommendation.
                if n.supported_patterns.is_empty() && n.bounds.is_none() {
                    return Ok(StrategyOutcome {
                        strategy: StrategyRecord {
                            tier: ExecutionTier::VisualFallback,
                            mechanism: "tier3:visual_evidence_required".into(),
                            reason: format!(
                                "control '{}' ({}) exposes no UIA patterns or bounds; visual inspection recommended",
                                n.name, n.role
                            ),
                            fallbacks_attempted: vec![
                                "tier1:no_uia_patterns".into(),
                                "tier2:no_bounding_rect".into(),
                            ],
                        },
                        data: Some(json!({ "visual_fallback_recommended": true, "ref_id": n.ref_id })),
                        visual_fallback_recommended: true,
                    });
                }
                let strat = backend
                    .act_on_node_semantic(req.action, n, req.text.as_deref(), req.delta_y)
                    .await?;
                Ok(StrategyOutcome {
                    strategy: strat,
                    data: None,
                    visual_fallback_recommended: false,
                })
            }
        }

        ActionKind::TypeText | ActionKind::SetValue => {
            let text = req.text.as_deref().unwrap_or_default();
            if let Some(n) = node {
                if n.scope == RefScope::Browser {
                    let bid = parse_backend_dom_id(n)?;
                    cdp.type_into_node(tab_id, bid, text, req.action == ActionKind::SetValue)
                        .await?;
                    Ok(StrategyOutcome {
                        strategy: StrategyRecord {
                            tier: ExecutionTier::NativeSemantic,
                            mechanism: format!("cdp:{}", req.action.as_str()),
                            reason: format!("entered text into browser node {} via CDP", n.ref_id),
                            fallbacks_attempted: vec![],
                        },
                        data: None,
                        visual_fallback_recommended: false,
                    })
                } else {
                    let strat = backend
                        .act_on_node_semantic(req.action, n, Some(text), req.delta_y)
                        .await?;
                    Ok(StrategyOutcome {
                        strategy: strat,
                        data: None,
                        visual_fallback_recommended: false,
                    })
                }
            } else {
                backend.type_text(text).await?;
                Ok(StrategyOutcome {
                    strategy: StrategyRecord {
                        tier: ExecutionTier::DirectInput,
                        mechanism: "direct_input:SendInput(unicode)".into(),
                        reason: "typed text directly into currently focused control".into(),
                        fallbacks_attempted: vec![],
                    },
                    data: None,
                    visual_fallback_recommended: false,
                })
            }
        }
    }
}

async fn browser_navigate_uia_fallback(backend: &dyn DesktopBackend, url: &str) -> Result<String> {
    if let Ok(wins) = backend.find_windows_by_app("chrome").await {
        if let Some(w) = wins.first() {
            let _ = backend.focus_window(&w.id).await;
            if let Ok(snap) = backend.capture_ax_tree(Some(&w.id), 64, 8).await {
                if let Some(omnibox) = snap.nodes.iter().find(|n| {
                    n.automation_id
                        .as_deref()
                        .map(|a| a.eq_ignore_ascii_case("omnibox"))
                        .unwrap_or(false)
                        || n.name.to_ascii_lowercase().contains("address")
                }) {
                    let _ = backend
                        .act_on_node_semantic(ActionKind::SetValue, omnibox, Some(url), None)
                        .await;
                    let _ = backend.press_keys("enter").await;
                    return Ok("uia3:omnibox+enter".into());
                }
            }
            backend.press_keys("ctrl+l").await?;
            backend.type_text(url).await?;
            backend.press_keys("enter").await?;
            return Ok("direct_input:ctrl+l+type+enter".into());
        }
    }
    backend.open_url(url).await?;
    Ok("win32:ShellExecuteW(url)".into())
}

pub fn parse_backend_dom_id(node: &AxNode) -> Result<i64> {
    node.backend_id
        .as_deref()
        .ok_or_else(|| anyhow!("browser node '{}' has no backendDOMNodeId", node.ref_id))?
        .parse()
        .map_err(|e| anyhow!("invalid backendDOMNodeId on '{}': {e}", node.ref_id))
}
