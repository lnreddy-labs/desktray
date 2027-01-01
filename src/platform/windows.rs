//! Native Windows backend using UI Automation 3 (`IUIAutomation`) with:
//! - Dedicated persistent MTA COM worker thread (reuses `IUIAutomation` & `IUIAutomationCacheRequest`)
//! - Batched cross-process property & control-pattern caching (`GetFirstChildElementBuildCache`)
//! - Semantic pattern-first actuation (`Invoke`, `Value`, `Text`, `Toggle`, `ExpandCollapse`,
//!   `SelectionItem`, `Scroll`, `Window`) with Tier 2 `SendInput` fallback
//! - Out-of-process WinEvent accessibility listener for event-driven cache invalidation
//! - Win32 `SendInput`, `ShellExecuteW`, and `RegisterHotKey` for the global kill switch

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Instant;
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use windows::core::{BSTR, PCWSTR, VARIANT};
use windows::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::ProcessStatus::GetModuleBaseNameW;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern, IUIAutomationScrollPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTextPattern, IUIAutomationTogglePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, IUIAutomationWindowPattern,
    ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement, ScrollAmount_NoAmount,
    SetWinEventHook, TreeScope_Descendants, TreeScope_Element, UnhookWinEvent,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ClassNamePropertyId, UIA_ComboBoxControlTypeId,
    UIA_ControlTypePropertyId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId, UIA_ExpandCollapsePatternId,
    UIA_HasKeyboardFocusPropertyId, UIA_HyperlinkControlTypeId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_IsInvokePatternAvailablePropertyId, UIA_IsOffscreenPropertyId,
    UIA_IsScrollPatternAvailablePropertyId, UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_IsSelectionPatternAvailablePropertyId, UIA_IsTextPatternAvailablePropertyId,
    UIA_IsTogglePatternAvailablePropertyId, UIA_IsValuePatternAvailablePropertyId,
    UIA_IsWindowPatternAvailablePropertyId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
    UIA_NamePropertyId, UIA_ProcessIdPropertyId, UIA_RadioButtonControlTypeId,
    UIA_RuntimeIdPropertyId, UIA_ScrollPatternId, UIA_SelectionItemIsSelectedPropertyId,
    UIA_SelectionItemPatternId, UIA_TabItemControlTypeId, UIA_TextPatternId,
    UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId, UIA_TreeItemControlTypeId,
    UIA_ValuePatternId, UIA_ValueValuePropertyId, UIA_WindowPatternId, HWINEVENTHOOK,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, SendInput, SetFocus, HOT_KEY_MODIFIERS, INPUT, INPUT_0, INPUT_KEYBOARD,
    INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F10, VK_F11, VK_F12,
    VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN,
    VK_MENU, VK_NEXT, VK_PAUSE, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetMessageW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW, SetCursorPos,
    SetForegroundWindow, ShowWindow, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_FOCUS,
    EVENT_OBJECT_REORDER, EVENT_OBJECT_STATECHANGE, EVENT_OBJECT_VALUECHANGE,
    EVENT_SYSTEM_FOREGROUND, MSG, SW_RESTORE, SW_SHOWNORMAL, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_CLOSE, WM_HOTKEY,
};

use crate::models::{
    ActionKind, AxNode, AxSnapshot, ExecutionTier, Rect, RefScope, SnapshotMode, SnapshotRequest,
    StrategyRecord, WindowInfo,
};
use crate::platform::{compute_tree_hash, DesktopBackend};
use crate::session::{ElementLocatorHint, UiChangeEvent};

const KILL_SWITCH_HOTKEY_ID: i32 = 0xD75A;

static WIN_EVENT_TX: OnceLock<broadcast::Sender<UiChangeEvent>> = OnceLock::new();

enum UiaCommand {
    CaptureSnapshot {
        req: SnapshotRequest,
        default_max_nodes: usize,
        default_max_depth: usize,
        reply: oneshot::Sender<Result<AxSnapshot>>,
    },
    ActOnNode {
        action: ActionKind,
        node: AxNode,
        text: Option<String>,
        delta_y: Option<i32>,
        reply: oneshot::Sender<Result<StrategyRecord>>,
    },
    ReadContent {
        node: Option<AxNode>,
        window_id: Option<String>,
        reply: oneshot::Sender<Result<String>>,
    },
    ReacquireNode {
        hint: ElementLocatorHint,
        reply: oneshot::Sender<Result<Option<AxNode>>>,
    },
    CloseWindowPattern {
        window_id: String,
        reply: oneshot::Sender<Result<bool>>,
    },
}

pub struct WindowsBackend {
    worker_tx: mpsc::Sender<UiaCommand>,
    uia_calls: Arc<AtomicU64>,
    ui_events: broadcast::Sender<UiChangeEvent>,
}

impl WindowsBackend {
    pub fn new(enable_uia_events: bool) -> Result<Self> {
        let (worker_tx, worker_rx) = mpsc::channel::<UiaCommand>();
        let uia_calls = Arc::new(AtomicU64::new(0));
        let uia_calls_worker = uia_calls.clone();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);

        // Spawn a single persistent MTA COM worker thread so IUIAutomation and
        // IUIAutomationCacheRequest are created ONCE and reused across all calls.
        std::thread::Builder::new()
            .name("desktray-uia3-worker".into())
            .spawn(move || {
                uia_worker_loop(worker_rx, uia_calls_worker, init_tx);
            })
            .context("failed to spawn UIA3 worker thread")?;

        init_rx
            .recv()
            .context("UIA3 worker terminated during COM initialization")??;

        let ui_events = WIN_EVENT_TX
            .get_or_init(|| {
                let (tx, _) = broadcast::channel(256);
                tx
            })
            .clone();

        if enable_uia_events {
            spawn_win_event_listener();
        }

        Ok(Self {
            worker_tx,
            uia_calls,
            ui_events,
        })
    }
}

/// Out-of-process WinEvent listener driving event-based cache invalidation
/// for focus shifts, window opens/closes, structure reorders, and value/state changes.
fn spawn_win_event_listener() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("desktray-winevent-watcher".into())
            .spawn(|| unsafe {
                let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
                let hook_fg = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(win_event_callback),
                    0,
                    0,
                    flags,
                );
                let hook_obj = SetWinEventHook(
                    EVENT_OBJECT_CREATE,
                    EVENT_OBJECT_VALUECHANGE,
                    None,
                    Some(win_event_callback),
                    0,
                    0,
                    flags,
                );
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {}
                if !hook_fg.is_invalid() {
                    let _ = UnhookWinEvent(hook_fg);
                }
                if !hook_obj.is_invalid() {
                    let _ = UnhookWinEvent(hook_obj);
                }
            });
    });
}

unsafe extern "system" fn win_event_callback(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    let Some(tx) = WIN_EVENT_TX.get() else {
        return;
    };
    let wid = if hwnd.0.is_null() {
        None
    } else {
        Some((hwnd.0 as isize).to_string())
    };
    let ev = match event {
        EVENT_SYSTEM_FOREGROUND => UiChangeEvent::FocusChanged { window_id: wid },
        EVENT_OBJECT_FOCUS => UiChangeEvent::FocusChanged { window_id: wid },
        EVENT_OBJECT_CREATE if id_object == 0 => {
            if let Some(w) = wid {
                UiChangeEvent::WindowOpened { window_id: w }
            } else {
                return;
            }
        }
        EVENT_OBJECT_DESTROY if id_object == 0 => {
            if let Some(w) = wid {
                UiChangeEvent::WindowClosed { window_id: w }
            } else {
                return;
            }
        }
        EVENT_OBJECT_REORDER => UiChangeEvent::StructureChanged { window_id: wid },
        EVENT_OBJECT_STATECHANGE | EVENT_OBJECT_VALUECHANGE => UiChangeEvent::PropertyChanged {
            window_id: wid,
            runtime_id: None,
        },
        _ => return,
    };
    let _ = tx.send(ev);
}

/// Spawn a dedicated message-loop thread that listens for the global kill-switch hotkey
/// (defaults to `Ctrl+Shift+F12`, since Windows reserves bare `F12` for the debugger).
pub fn spawn_kill_switch_listener(
    hotkey_name: &str,
    on_trigger: impl Fn(String) + Send + Sync + 'static,
    shutdown: CancellationToken,
) {
    let label = hotkey_name.to_string();
    let Some((mods, vk)) = parse_hotkey(&label) else {
        tracing::warn!("invalid kill-switch hotkey '{label}' (try e.g. 'Ctrl+Shift+F12')");
        return;
    };
    std::thread::spawn(move || unsafe {
        if let Err(err) = RegisterHotKey(
            HWND::default(),
            KILL_SWITCH_HOTKEY_ID,
            mods | MOD_NOREPEAT,
            vk.0 as u32,
        ) {
            tracing::warn!(
                "failed to register global kill-switch hotkey '{label}': {err} (Windows reserves bare F12 for the debugger; try 'Ctrl+Shift+F12')"
            );
            return;
        }
        tracing::info!("registered global kill-switch hotkey: {label}");
        let mut msg = MSG::default();
        while !shutdown.is_cancelled() {
            let res = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if res.0 <= 0 {
                break;
            }
            if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == KILL_SWITCH_HOTKEY_ID {
                on_trigger(format!("global hotkey {label} pressed"));
            }
        }
    });
}

fn parse_hotkey(spec: &str) -> Option<(HOT_KEY_MODIFIERS, VIRTUAL_KEY)> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut key: Option<VIRTUAL_KEY> = None;
    for raw in spec.split('+') {
        let tok = raw.trim().to_ascii_uppercase();
        if tok.is_empty() {
            continue;
        }
        match tok.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "SHIFT" => mods |= MOD_SHIFT,
            "ALT" => mods |= MOD_ALT,
            "WIN" | "SUPER" | "META" => mods |= MOD_WIN,
            "F1" => key = Some(VK_F1),
            "F2" => key = Some(VK_F2),
            "F3" => key = Some(VK_F3),
            "F4" => key = Some(VK_F4),
            "F5" => key = Some(VK_F5),
            "F6" => key = Some(VK_F6),
            "F7" => key = Some(VK_F7),
            "F8" => key = Some(VK_F8),
            "F9" => key = Some(VK_F9),
            "F10" => key = Some(VK_F10),
            "F11" => key = Some(VK_F11),
            "F12" => key = Some(VK_F12),
            "ESC" | "ESCAPE" => key = Some(VK_ESCAPE),
            "PAUSE" | "BREAK" => key = Some(VK_PAUSE),
            "SPACE" => key = Some(VK_SPACE),
            s if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() => {
                key = Some(VIRTUAL_KEY(s.as_bytes()[0] as u16));
            }
            _ => return None,
        }
    }
    key.map(|vk| (mods, vk))
}

#[async_trait]
impl DesktopBackend for WindowsBackend {
    fn name(&self) -> &'static str {
        "windows-uia3"
    }

    fn subscribe_ui_events(&self) -> Option<broadcast::Receiver<UiChangeEvent>> {
        Some(self.ui_events.subscribe())
    }

    fn uia_call_count(&self) -> u64 {
        self.uia_calls.load(Ordering::SeqCst)
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        tokio::task::spawn_blocking(list_windows_sync)
            .await
            .context("list_windows task panicked")?
    }

    async fn capture_ax_tree(
        &self,
        window_id: Option<&str>,
        max_nodes: usize,
        max_depth: usize,
    ) -> Result<AxSnapshot> {
        let req = SnapshotRequest {
            window_id: window_id.map(str::to_string),
            mode: SnapshotMode::Full,
            max_nodes: Some(max_nodes),
            max_depth: Some(max_depth),
            ..Default::default()
        };
        self.capture_snapshot(&req, max_nodes, max_depth).await
    }

    async fn capture_snapshot(
        &self,
        req: &SnapshotRequest,
        default_max_nodes: usize,
        default_max_depth: usize,
    ) -> Result<AxSnapshot> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.worker_tx
            .send(UiaCommand::CaptureSnapshot {
                req: req.clone(),
                default_max_nodes,
                default_max_depth,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("UIA3 worker channel closed"))?;
        reply_rx.await.context("UIA3 capture_snapshot cancelled")?
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        let raw = parse_hwnd_raw(window_id)?;
        tokio::task::spawn_blocking(move || unsafe {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(hwnd);
            Ok(())
        })
        .await
        .context("focus_window task panicked")?
    }

    async fn close_window(&self, window_id: &str) -> Result<()> {
        // Tier 1: Try UIA3 WindowPattern.Close first, falling back to WM_CLOSE.
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .worker_tx
            .send(UiaCommand::CloseWindowPattern {
                window_id: window_id.to_string(),
                reply: reply_tx,
            })
            .is_ok()
        {
            if let Ok(Ok(true)) = reply_rx.await {
                return Ok(());
            }
        }
        let raw = parse_hwnd_raw(window_id)?;
        tokio::task::spawn_blocking(move || unsafe {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0))
                .context("PostMessageW(WM_CLOSE) failed")?;
            Ok(())
        })
        .await
        .context("close_window task panicked")?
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
        delta_y: Option<i32>,
    ) -> Result<StrategyRecord> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.worker_tx
            .send(UiaCommand::ActOnNode {
                action,
                node: node.clone(),
                text: text.map(str::to_string),
                delta_y,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("UIA3 worker channel closed"))?;
        reply_rx.await.context("UIA3 act_on_node cancelled")?
    }

    async fn read_content(
        &self,
        node: Option<&AxNode>,
        window_id: Option<&str>,
    ) -> Result<String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.worker_tx
            .send(UiaCommand::ReadContent {
                node: node.cloned(),
                window_id: window_id.map(str::to_string),
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("UIA3 worker channel closed"))?;
        reply_rx.await.context("UIA3 read_content cancelled")?
    }

    async fn reacquire_node(&self, hint: &ElementLocatorHint) -> Result<Option<AxNode>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.worker_tx
            .send(UiaCommand::ReacquireNode {
                hint: hint.clone(),
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("UIA3 worker channel closed"))?;
        reply_rx.await.context("UIA3 reacquire_node cancelled")?
    }

    async fn click_point(&self, x: i32, y: i32, action: ActionKind) -> Result<()> {
        tokio::task::spawn_blocking(move || send_mouse_click(x, y, action))
            .await
            .context("click_point task panicked")?
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        let s = text.to_string();
        tokio::task::spawn_blocking(move || send_unicode_text(&s))
            .await
            .context("type_text task panicked")?
    }

    async fn press_keys(&self, keys: &str) -> Result<()> {
        let k = keys.to_string();
        tokio::task::spawn_blocking(move || send_key_chord(&k))
            .await
            .context("press_keys task panicked")?
    }

    async fn scroll(&self, delta_y: i32) -> Result<()> {
        tokio::task::spawn_blocking(move || send_scroll(delta_y))
            .await
            .context("scroll task panicked")?
    }

    async fn open_app(&self, app: &str, args: &[String]) -> Result<()> {
        let app_s = app.to_string();
        let args_s = args.join(" ");
        tokio::task::spawn_blocking(move || unsafe {
            let op = to_wide("open");
            let file = to_wide(&app_s);
            let params = to_wide(&args_s);
            let params_ptr = if args_s.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(params.as_ptr())
            };
            let res = ShellExecuteW(
                HWND::default(),
                PCWSTR(op.as_ptr()),
                PCWSTR(file.as_ptr()),
                params_ptr,
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
            if (res.0 as isize) <= 32 {
                return Err(anyhow!(
                    "ShellExecuteW failed launching '{app_s}' (code {})",
                    res.0 as isize
                ));
            }
            Ok(())
        })
        .await
        .context("open_app task panicked")?
    }

    async fn open_url(&self, url: &str) -> Result<()> {
        let u = url.to_string();
        self.open_app(&u, &[]).await
    }
}

/// Persistent MTA COM worker loop holding one `IUIAutomation` and one reusable `IUIAutomationCacheRequest`.
fn uia_worker_loop(
    rx: mpsc::Receiver<UiaCommand>,
    uia_calls: Arc<AtomicU64>,
    init_tx: mpsc::SyncSender<Result<()>>,
) {
    let _com = match ComGuard::init() {
        Ok(c) => c,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let (automation, walker, cache_req) = unsafe {
        let automation: IUIAutomation =
            match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .context("failed to instantiate CUIAutomation")
            {
                Ok(a) => a,
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };
        let walker = match automation
            .ControlViewWalker()
            .context("ControlViewWalker failed")
        {
            Ok(w) => w,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };
        let cache_req = match build_cache_request(&automation) {
            Ok(c) => c,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };
        (automation, walker, cache_req)
    };

    let _ = init_tx.send(Ok(()));

    while let Ok(cmd) = rx.recv() {
        match cmd {
            UiaCommand::CaptureSnapshot {
                req,
                default_max_nodes,
                default_max_depth,
                reply,
            } => {
                let res = unsafe {
                    capture_snapshot_cached(
                        &automation,
                        &walker,
                        &cache_req,
                        &req,
                        default_max_nodes,
                        default_max_depth,
                        &uia_calls,
                    )
                };
                let _ = reply.send(res);
            }
            UiaCommand::ActOnNode {
                action,
                node,
                text,
                delta_y,
                reply,
            } => {
                let res = unsafe {
                    act_on_node_semantic_worker(
                        &automation,
                        &walker,
                        &cache_req,
                        action,
                        &node,
                        text.as_deref(),
                        delta_y,
                        &uia_calls,
                    )
                };
                let _ = reply.send(res);
            }
            UiaCommand::ReadContent {
                node,
                window_id,
                reply,
            } => {
                let res = unsafe {
                    read_content_worker(
                        &automation,
                        &walker,
                        &cache_req,
                        node.as_ref(),
                        window_id.as_deref(),
                        &uia_calls,
                    )
                };
                let _ = reply.send(res);
            }
            UiaCommand::ReacquireNode { hint, reply } => {
                let res = unsafe {
                    reacquire_node_worker(&automation, &walker, &cache_req, &hint, &uia_calls)
                };
                let _ = reply.send(res);
            }
            UiaCommand::CloseWindowPattern { window_id, reply } => {
                let res = unsafe { close_window_pattern_worker(&automation, &window_id, &uia_calls) };
                let _ = reply.send(res);
            }
        }
    }
}

/// Build an `IUIAutomationCacheRequest` fetching all required properties & pattern-availability
/// flags in a SINGLE cross-process UIA3 IPC round trip per element.
unsafe fn build_cache_request(automation: &IUIAutomation) -> Result<IUIAutomationCacheRequest> {
    let req = automation
        .CreateCacheRequest()
        .context("CreateCacheRequest failed")?;
    req.SetTreeScope(TreeScope_Element)
        .context("SetTreeScope failed")?;
    for prop in [
        UIA_NamePropertyId,
        UIA_AutomationIdPropertyId,
        UIA_ControlTypePropertyId,
        UIA_ClassNamePropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_IsEnabledPropertyId,
        UIA_IsOffscreenPropertyId,
        UIA_HasKeyboardFocusPropertyId,
        UIA_ProcessIdPropertyId,
        UIA_RuntimeIdPropertyId,
        UIA_ValueValuePropertyId,
        UIA_IsInvokePatternAvailablePropertyId,
        UIA_IsValuePatternAvailablePropertyId,
        UIA_IsTextPatternAvailablePropertyId,
        UIA_IsSelectionPatternAvailablePropertyId,
        UIA_IsSelectionItemPatternAvailablePropertyId,
        UIA_IsTogglePatternAvailablePropertyId,
        UIA_IsExpandCollapsePatternAvailablePropertyId,
        UIA_IsScrollPatternAvailablePropertyId,
        UIA_IsWindowPatternAvailablePropertyId,
        UIA_ToggleToggleStatePropertyId,
        UIA_ExpandCollapseExpandCollapseStatePropertyId,
        UIA_SelectionItemIsSelectedPropertyId,
    ] {
        let _ = req.AddProperty(prop);
    }
    Ok(req)
}

unsafe fn cached_bool(elem: &IUIAutomationElement, prop_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID) -> Option<bool> {
    elem.GetCachedPropertyValue(prop_id)
        .ok()
        .and_then(|v| bool::try_from(&v).ok())
}

unsafe fn cached_i32(elem: &IUIAutomationElement, prop_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID) -> Option<i32> {
    elem.GetCachedPropertyValue(prop_id)
        .ok()
        .and_then(|v| i32::try_from(&v).ok())
}

unsafe fn cached_string(elem: &IUIAutomationElement, prop_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID) -> Option<String> {
    elem.GetCachedPropertyValue(prop_id).ok().and_then(|v| {
        let s = v.to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    })
}

unsafe fn runtime_id_string(elem: &IUIAutomationElement) -> Option<String> {
    let psa = elem.GetRuntimeId().ok()?;
    if psa.is_null() {
        return None;
    }
    // Extract safe-array int32 elements via windows SafeArray helpers.
    let (Ok(lbound), Ok(ubound)) = (
        windows::Win32::System::Ole::SafeArrayGetLBound(psa, 1),
        windows::Win32::System::Ole::SafeArrayGetUBound(psa, 1),
    ) else {
        let _ = windows::Win32::System::Ole::SafeArrayDestroy(psa);
        return None;
    };
    if ubound < lbound {
        let _ = windows::Win32::System::Ole::SafeArrayDestroy(psa);
        return None;
    }
    let mut parts = Vec::with_capacity((ubound - lbound + 1) as usize);
    for idx in lbound..=ubound {
        let mut val: i32 = 0;
        if windows::Win32::System::Ole::SafeArrayGetElement(
            psa,
            &idx,
            &mut val as *mut i32 as *mut core::ffi::c_void,
        )
        .is_ok()
        {
            parts.push(val.to_string());
        }
    }
    let _ = windows::Win32::System::Ole::SafeArrayDestroy(psa);
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("-"))
    }
}

unsafe fn extract_cached_node(
    elem: &IUIAutomationElement,
    ref_id: String,
    depth: usize,
    window_id: &str,
) -> AxNode {
    let ctrl_type = elem.CachedControlType().unwrap_or_default();
    let role = role_name(ctrl_type.0);
    let interactive = is_interactive_control(ctrl_type.0);
    let name = elem.CachedName().map(|b| b.to_string()).unwrap_or_default();
    let automation_id = elem
        .CachedAutomationId()
        .map(|b| b.to_string())
        .ok()
        .filter(|s| !s.is_empty());
    let class_name = elem
        .CachedClassName()
        .map(|b| b.to_string())
        .ok()
        .filter(|s| !s.is_empty());
    let value = cached_string(elem, UIA_ValueValuePropertyId);
    let bounds = elem.CachedBoundingRectangle().ok().map(|r| Rect {
        x: r.left,
        y: r.top,
        width: (r.right - r.left).max(0),
        height: (r.bottom - r.top).max(0),
    });
    let enabled = elem.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
    let is_offscreen = elem.CachedIsOffscreen().map(|b| b.as_bool()).ok();
    let focused = elem
        .CachedHasKeyboardFocus()
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let pid = elem.CachedProcessId().ok().map(|p| p as u32);
    let backend_id = runtime_id_string(elem);

    let mut supported_patterns = Vec::new();
    for (prop, label) in [
        (UIA_IsInvokePatternAvailablePropertyId, "Invoke"),
        (UIA_IsValuePatternAvailablePropertyId, "Value"),
        (UIA_IsTextPatternAvailablePropertyId, "Text"),
        (UIA_IsSelectionPatternAvailablePropertyId, "Selection"),
        (UIA_IsSelectionItemPatternAvailablePropertyId, "SelectionItem"),
        (UIA_IsTogglePatternAvailablePropertyId, "Toggle"),
        (UIA_IsExpandCollapsePatternAvailablePropertyId, "ExpandCollapse"),
        (UIA_IsScrollPatternAvailablePropertyId, "Scroll"),
        (UIA_IsWindowPatternAvailablePropertyId, "Window"),
    ] {
        if cached_bool(elem, prop) == Some(true) {
            supported_patterns.push(label.to_string());
        }
    }

    let is_toggled = cached_i32(elem, UIA_ToggleToggleStatePropertyId).map(|s| s == 1);
    let is_expanded =
        cached_i32(elem, UIA_ExpandCollapseExpandCollapseStatePropertyId).map(|s| s == 1 || s == 2);
    let is_selected = cached_bool(elem, UIA_SelectionItemIsSelectedPropertyId);

    AxNode {
        ref_id,
        scope: RefScope::Desktop,
        role: role.to_string(),
        name,
        value,
        automation_id,
        enabled,
        focused,
        interactive,
        depth,
        bounds,
        backend_id,
        class_name,
        is_offscreen,
        pid,
        window_id: Some(window_id.to_string()),
        supported_patterns,
        is_toggled,
        is_expanded,
        is_selected,
    }
}

unsafe fn capture_snapshot_cached(
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    cache_req: &IUIAutomationCacheRequest,
    req: &SnapshotRequest,
    default_max_nodes: usize,
    default_max_depth: usize,
    uia_calls: &AtomicU64,
) -> Result<AxSnapshot> {
    let start = Instant::now();
    let max_nodes = req.max_nodes.unwrap_or(default_max_nodes);
    let max_depth = req.max_depth.unwrap_or(default_max_depth);
    let hwnd = match req.window_id.as_deref() {
        Some(id) => parse_hwnd(id)?,
        None => GetForegroundWindow(),
    };
    if hwnd.0.is_null() {
        return Err(anyhow!("no foreground window available"));
    }
    let target_id = (hwnd.0 as isize).to_string();
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let process_name = query_process_name(pid);

    // Fast path for Focused mode: 1 cross-process UIA call without walking the tree!
    if req.mode == SnapshotMode::Focused {
        uia_calls.fetch_add(1, Ordering::SeqCst);
        let focused = automation
            .GetFocusedElementBuildCache(cache_req)
            .context("GetFocusedElementBuildCache failed")?;
        let node = extract_cached_node(&focused, "@e1".into(), 0, &target_id);
        let title = get_window_title_hwnd(hwnd);
        let nodes = vec![node];
        let tree_hash = compute_tree_hash(&nodes);
        return Ok(AxSnapshot {
            snapshot_id: Uuid::new_v4().to_string(),
            scope: RefScope::Desktop,
            target_id,
            title,
            captured_at: Utc::now(),
            tree_hash,
            truncated: false,
            nodes,
            pid: Some(pid),
            process_name: Some(process_name),
            scope_mode: SnapshotMode::Focused,
            from_cache: false,
            uia_calls: 1,
            duration_ms: start.elapsed().as_millis() as u64,
        });
    }

    let mut local_calls = 1usize;
    let root = automation
        .ElementFromHandleBuildCache(hwnd, cache_req)
        .context("ElementFromHandleBuildCache failed")?;
    let title = root
        .CachedName()
        .map(|b| b.to_string())
        .unwrap_or_else(|_| get_window_title_hwnd(hwnd));

    // Fast targeted path for Element / Subtree when selector specifies AutomationId or exact Name.
    if matches!(req.mode, SnapshotMode::Element | SnapshotMode::Subtree) {
        if let Some(ref sel) = req.selector {
            let cond = if let Some(ref aid) = sel.automation_id {
                automation
                    .CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(aid.as_str()))
                    .ok()
            } else if let Some(ref name) = sel.name {
                automation
                    .CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(name.as_str()))
                    .ok()
            } else {
                None
            };
            if let Some(condition) = cond {
                local_calls += 1;
                if let Ok(found) = root.FindFirstBuildCache(TreeScope_Descendants, &condition, cache_req) {
                    let mut nodes = Vec::new();
                    let mut truncated = false;
                    if req.mode == SnapshotMode::Element {
                        nodes.push(extract_cached_node(&found, "@e1".into(), 0, &target_id));
                    } else {
                        walk_uia_cached(
                            walker,
                            cache_req,
                            &found,
                            0,
                            max_depth,
                            max_nodes,
                            req.include_offscreen,
                            &target_id,
                            &mut nodes,
                            &mut truncated,
                            &mut local_calls,
                        );
                    }
                    uia_calls.fetch_add(local_calls as u64, Ordering::SeqCst);
                    let tree_hash = compute_tree_hash(&nodes);
                    return Ok(AxSnapshot {
                        snapshot_id: Uuid::new_v4().to_string(),
                        scope: RefScope::Desktop,
                        target_id,
                        title,
                        captured_at: Utc::now(),
                        tree_hash,
                        truncated,
                        nodes,
                        pid: Some(pid),
                        process_name: Some(process_name),
                        scope_mode: req.mode,
                        from_cache: false,
                        uia_calls: local_calls,
                        duration_ms: start.elapsed().as_millis() as u64,
                    });
                }
            }
        }
    }

    let mut nodes = Vec::new();
    let mut truncated = false;
    walk_uia_cached(
        walker,
        cache_req,
        &root,
        0,
        max_depth,
        max_nodes,
        req.include_offscreen,
        &target_id,
        &mut nodes,
        &mut truncated,
        &mut local_calls,
    );

    if let Some(ref sel) = req.selector {
        nodes.retain(|n| sel.matches(n));
        if let Some(idx) = sel.index {
            nodes = nodes.into_iter().skip(idx).take(1).collect();
        }
    }

    uia_calls.fetch_add(local_calls as u64, Ordering::SeqCst);
    let tree_hash = compute_tree_hash(&nodes);

    Ok(AxSnapshot {
        snapshot_id: Uuid::new_v4().to_string(),
        scope: RefScope::Desktop,
        target_id,
        title,
        captured_at: Utc::now(),
        tree_hash,
        truncated,
        nodes,
        pid: Some(pid),
        process_name: Some(process_name),
        scope_mode: req.mode,
        from_cache: false,
        uia_calls: local_calls,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_uia_cached(
    walker: &IUIAutomationTreeWalker,
    cache_req: &IUIAutomationCacheRequest,
    elem: &IUIAutomationElement,
    depth: usize,
    max_depth: usize,
    max_nodes: usize,
    include_offscreen: bool,
    window_id: &str,
    out: &mut Vec<AxNode>,
    truncated: &mut bool,
    calls: &mut usize,
) {
    if out.len() >= max_nodes {
        *truncated = true;
        return;
    }

    let is_offscreen = elem.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
    if is_offscreen && !include_offscreen && depth > 0 {
        return;
    }

    let ctrl_type = elem.CachedControlType().unwrap_or_default();
    let interactive = is_interactive_control(ctrl_type.0);
    let name = elem.CachedName().map(|b| b.to_string()).unwrap_or_default();

    if interactive || (!name.trim().is_empty() && depth <= 2) {
        let ref_id = format!("@e{}", out.len() + 1);
        out.push(extract_cached_node(elem, ref_id, depth, window_id));
    }

    if depth >= max_depth {
        return;
    }
    *calls += 1;
    let mut child = walker.GetFirstChildElementBuildCache(elem, cache_req).ok();
    while let Some(c) = child {
        walk_uia_cached(
            walker,
            cache_req,
            &c,
            depth + 1,
            max_depth,
            max_nodes,
            include_offscreen,
            window_id,
            out,
            truncated,
            calls,
        );
        if *truncated {
            break;
        }
        *calls += 1;
        child = walker.GetNextSiblingElementBuildCache(&c, cache_req).ok();
    }
}

/// Locate a live `IUIAutomationElement` matching an `AxNode` using:
/// 1) AutomationId property condition (fast native search)
/// 2) Name property condition (fast native search)
/// 3) Cached tree walk matching RuntimeId / AutomationId / Role+Name.
unsafe fn locate_live_element(
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    cache_req: &IUIAutomationCacheRequest,
    window_id: Option<&str>,
    runtime_id: Option<&str>,
    automation_id: Option<&str>,
    role: &str,
    name: &str,
    uia_calls: &AtomicU64,
) -> Result<Option<IUIAutomationElement>> {
    let hwnd = match window_id {
        Some(id) => parse_hwnd(id)?,
        None => GetForegroundWindow(),
    };
    if hwnd.0.is_null() {
        return Ok(None);
    }
    uia_calls.fetch_add(1, Ordering::SeqCst);
    let root = automation
        .ElementFromHandleBuildCache(hwnd, cache_req)
        .context("ElementFromHandleBuildCache failed")?;

    // 1. Direct FindFirst by AutomationId (1 cross-process search).
    if let Some(aid) = automation_id {
        if !aid.is_empty() {
            if let Ok(cond) =
                automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(aid))
            {
                uia_calls.fetch_add(1, Ordering::SeqCst);
                if let Ok(el) = root.FindFirstBuildCache(TreeScope_Descendants, &cond, cache_req) {
                    return Ok(Some(el));
                }
            }
        }
    }

    // 2. Direct FindFirst by exact Name.
    if !name.is_empty() {
        if let Ok(cond) =
            automation.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(name))
        {
            uia_calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(el) = root.FindFirstBuildCache(TreeScope_Descendants, &cond, cache_req) {
                let ctype = el.CachedControlType().unwrap_or_default();
                if role.is_empty() || role_name(ctype.0).eq_ignore_ascii_case(role) {
                    return Ok(Some(el));
                }
            }
        }
    }

    // 3. Fallback bounded cached walk matching RuntimeId.
    if let Some(target_rid) = runtime_id {
        let mut stack = vec![(root, 0usize)];
        let mut visited = 0usize;
        while let Some((el, depth)) = stack.pop() {
            if visited >= 300 {
                break;
            }
            visited += 1;
            if runtime_id_string(&el).as_deref() == Some(target_rid) {
                return Ok(Some(el));
            }
            if depth < 12 {
                uia_calls.fetch_add(1, Ordering::SeqCst);
                let mut child = walker.GetFirstChildElementBuildCache(&el, cache_req).ok();
                while let Some(c) = child {
                    uia_calls.fetch_add(1, Ordering::SeqCst);
                    let next = walker.GetNextSiblingElementBuildCache(&c, cache_req).ok();
                    stack.push((c, depth + 1));
                    child = next;
                }
            }
        }
    }

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
unsafe fn act_on_node_semantic_worker(
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    cache_req: &IUIAutomationCacheRequest,
    action: ActionKind,
    node: &AxNode,
    text: Option<&str>,
    delta_y: Option<i32>,
    uia_calls: &AtomicU64,
) -> Result<StrategyRecord> {
    let mut fallbacks = Vec::new();
    let live = locate_live_element(
        automation,
        walker,
        cache_req,
        node.window_id.as_deref(),
        node.backend_id.as_deref(),
        node.automation_id.as_deref(),
        &node.role,
        &node.name,
        uia_calls,
    )
    .ok()
    .flatten();

    match action {
        ActionKind::Click | ActionKind::Invoke => {
            if let Some(ref el) = live {
                if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                    pat.Invoke()?;
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "uia3:InvokePattern.Invoke".into(),
                        reason: "invoked control natively via UIA3 InvokePattern".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
                fallbacks.push("uia3:InvokePattern unavailable".into());
                if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                ) {
                    pat.Select()?;
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "uia3:SelectionItemPattern.Select".into(),
                        reason: "selected control via UIA3 SelectionItemPattern".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
                if let Ok(pat) =
                    el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                {
                    pat.Toggle()?;
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "uia3:TogglePattern.Toggle".into(),
                        reason: "toggled control via UIA3 TogglePattern".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
                if let Ok(rc) = el.CachedBoundingRectangle().or_else(|_| el.CurrentBoundingRectangle()) {
                    let cx = (rc.left + rc.right) / 2;
                    let cy = (rc.top + rc.bottom) / 2;
                    send_mouse_click(cx, cy, ActionKind::Click)?;
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::DirectInput,
                        mechanism: "direct_input:SendInput(live_bounds)".into(),
                        reason: "semantic patterns unavailable; clicked live bounding rect".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
            }
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                send_mouse_click(cx, cy, ActionKind::Click)?;
                return Ok(StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:SendInput(cached_bounds)".into(),
                    reason: "live UIA element unavailable; clicked cached bounds".into(),
                    fallbacks_attempted: fallbacks,
                });
            }
            Err(anyhow!("node '{}' has neither semantic pattern nor bounds", node.ref_id))
        }
        ActionKind::DoubleClick | ActionKind::RightClick => {
            let bounds = live
                .as_ref()
                .and_then(|el| el.CachedBoundingRectangle().ok())
                .map(|r| Rect {
                    x: r.left,
                    y: r.top,
                    width: (r.right - r.left).max(0),
                    height: (r.bottom - r.top).max(0),
                })
                .or(node.bounds)
                .ok_or_else(|| anyhow!("node '{}' has no bounding rectangle", node.ref_id))?;
            let (cx, cy) = bounds.center();
            send_mouse_click(cx, cy, action)?;
            Ok(StrategyRecord {
                tier: ExecutionTier::DirectInput,
                mechanism: format!("direct_input:SendInput({})", action.as_str()),
                reason: "dispatched mouse click at element center".into(),
                fallbacks_attempted: fallbacks,
            })
        }
        ActionKind::Toggle => {
            if let Some(ref el) = live {
                if let Ok(pat) =
                    el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                {
                    pat.Toggle()?;
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "uia3:TogglePattern.Toggle".into(),
                        reason: "toggled control natively via UIA3 TogglePattern".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
                fallbacks.push("uia3:TogglePattern unavailable".into());
            }
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                send_mouse_click(cx, cy, ActionKind::Click)?;
                return Ok(StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:ClickFallback".into(),
                    reason: "TogglePattern unavailable; fell back to click".into(),
                    fallbacks_attempted: fallbacks,
                });
            }
            Err(anyhow!("cannot toggle node '{}'", node.ref_id))
        }
        ActionKind::Expand | ActionKind::Collapse => {
            if let Some(ref el) = live {
                if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                    UIA_ExpandCollapsePatternId,
                ) {
                    if action == ActionKind::Expand {
                        pat.Expand()?;
                    } else {
                        pat.Collapse()?;
                    }
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: format!("uia3:ExpandCollapsePattern.{}", action.as_str()),
                        reason: "executed ExpandCollapsePattern natively".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
                fallbacks.push("uia3:ExpandCollapsePattern unavailable".into());
            }
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                send_mouse_click(cx, cy, ActionKind::Click)?;
                return Ok(StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:ClickFallback".into(),
                    reason: "ExpandCollapsePattern unavailable; fell back to click".into(),
                    fallbacks_attempted: fallbacks,
                });
            }
            Err(anyhow!("cannot {} node '{}'", action.as_str(), node.ref_id))
        }
        ActionKind::Select => {
            if let Some(ref el) = live {
                if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                ) {
                    pat.Select()?;
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "uia3:SelectionItemPattern.Select".into(),
                        reason: "selected item natively via UIA3 SelectionItemPattern".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
                fallbacks.push("uia3:SelectionItemPattern unavailable".into());
            }
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                send_mouse_click(cx, cy, ActionKind::Click)?;
                return Ok(StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:ClickFallback".into(),
                    reason: "SelectionItemPattern unavailable; fell back to click".into(),
                    fallbacks_attempted: fallbacks,
                });
            }
            Err(anyhow!("cannot select node '{}'", node.ref_id))
        }
        ActionKind::SetValue | ActionKind::TypeText => {
            let value = text.unwrap_or_default();
            if action == ActionKind::SetValue {
                if let Some(ref el) = live {
                    if let Ok(pat) =
                        el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    {
                        pat.SetValue(&BSTR::from(value))?;
                        return Ok(StrategyRecord {
                            tier: ExecutionTier::NativeSemantic,
                            mechanism: "uia3:ValuePattern.SetValue".into(),
                            reason: "set control value directly via UIA3 ValuePattern without cursor hijack".into(),
                            fallbacks_attempted: fallbacks,
                        });
                    }
                    fallbacks.push("uia3:ValuePattern unavailable".into());
                    let _ = el.SetFocus();
                } else if let Some(bounds) = node.bounds {
                    let (cx, cy) = bounds.center();
                    send_mouse_click(cx, cy, ActionKind::Click)?;
                }
                let _ = send_key_chord("ctrl+a");
                send_unicode_text(value)?;
                return Ok(StrategyRecord {
                    tier: ExecutionTier::DirectInput,
                    mechanism: "direct_input:SetFocus+CtrlA+SendInput".into(),
                    reason: "ValuePattern unavailable; replaced via focus + select-all + unicode input".into(),
                    fallbacks_attempted: fallbacks,
                });
            }

            // TypeText: focus via UIA3 SetFocus first (no mouse move!), fallback to click bounds.
            if let Some(ref el) = live {
                if el.SetFocus().is_ok() {
                    send_unicode_text(value)?;
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "uia3:SetFocus+SendInput(unicode)".into(),
                        reason: "focused control via UIA3 SetFocus and typed unicode text".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
                fallbacks.push("uia3:SetFocus failed".into());
            }
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                send_mouse_click(cx, cy, ActionKind::Click)?;
            }
            send_unicode_text(value)?;
            Ok(StrategyRecord {
                tier: ExecutionTier::DirectInput,
                mechanism: "direct_input:Click+SendInput(unicode)".into(),
                reason: "clicked bounds and typed unicode text".into(),
                fallbacks_attempted: fallbacks,
            })
        }
        ActionKind::Focus => {
            if let Some(ref el) = live {
                if el.SetFocus().is_ok() {
                    return Ok(StrategyRecord {
                        tier: ExecutionTier::NativeSemantic,
                        mechanism: "uia3:SetFocus".into(),
                        reason: "focused element natively via UIA3 SetFocus".into(),
                        fallbacks_attempted: fallbacks,
                    });
                }
                fallbacks.push("uia3:SetFocus failed".into());
            }
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                send_mouse_click(cx, cy, ActionKind::Click)?;
            }
            Ok(StrategyRecord {
                tier: ExecutionTier::DirectInput,
                mechanism: "direct_input:ClickToFocus".into(),
                reason: "focused element via click fallback".into(),
                fallbacks_attempted: fallbacks,
            })
        }
        ActionKind::Scroll => {
            let dy = delta_y.unwrap_or(-240);
            if let Some(ref el) = live {
                if let Ok(pat) =
                    el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                {
                    let v_amt = if dy < 0 {
                        ScrollAmount_LargeIncrement
                    } else {
                        ScrollAmount_LargeDecrement
                    };
                    if pat.Scroll(ScrollAmount_NoAmount, v_amt).is_ok() {
                        return Ok(StrategyRecord {
                            tier: ExecutionTier::NativeSemantic,
                            mechanism: "uia3:ScrollPattern.Scroll".into(),
                            reason: "scrolled container natively via UIA3 ScrollPattern".into(),
                            fallbacks_attempted: fallbacks,
                        });
                    }
                }
                fallbacks.push("uia3:ScrollPattern unavailable".into());
            }
            send_scroll(dy)?;
            Ok(StrategyRecord {
                tier: ExecutionTier::DirectInput,
                mechanism: "direct_input:SendInput(MOUSEEVENTF_WHEEL)".into(),
                reason: "scrolled via Win32 mouse wheel fallback".into(),
                fallbacks_attempted: fallbacks,
            })
        }
        other => Err(anyhow!("unsupported node action: {}", other.as_str())),
    }
}

/// Read document or control text via UIA3 `TextPattern` -> `ValuePattern` -> `CurrentName`.
unsafe fn read_content_worker(
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    cache_req: &IUIAutomationCacheRequest,
    node: Option<&AxNode>,
    window_id: Option<&str>,
    uia_calls: &AtomicU64,
) -> Result<String> {
    let target_el = if let Some(n) = node {
        locate_live_element(
            automation,
            walker,
            cache_req,
            window_id.or(n.window_id.as_deref()),
            n.backend_id.as_deref(),
            n.automation_id.as_deref(),
            &n.role,
            &n.name,
            uia_calls,
        )?
    } else {
        // Prefer Document control in target window, else focused element.
        let hwnd = match window_id {
            Some(id) => parse_hwnd(id)?,
            None => GetForegroundWindow(),
        };
        if !hwnd.0.is_null() {
            uia_calls.fetch_add(1, Ordering::SeqCst);
            let root = automation.ElementFromHandle(hwnd)?;
            let doc_cond = automation.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_DocumentControlTypeId.0),
            )?;
            uia_calls.fetch_add(1, Ordering::SeqCst);
            if let Ok(doc) = root.FindFirst(TreeScope_Descendants, &doc_cond) {
                Some(doc)
            } else {
                let edit_cond = automation.CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &VARIANT::from(UIA_EditControlTypeId.0),
                )?;
                uia_calls.fetch_add(1, Ordering::SeqCst);
                root.FindFirst(TreeScope_Descendants, &edit_cond)
                    .ok()
                    .or_else(|| automation.GetFocusedElement().ok())
            }
        } else {
            automation.GetFocusedElement().ok()
        }
    };

    let Some(el) = target_el else {
        return Ok(String::new());
    };

    // 1. TextPattern (best for Notepad, Word, rich editors, Documents).
    if let Ok(text_pat) = el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
        if let Ok(range) = text_pat.DocumentRange() {
            if let Ok(bstr) = range.GetText(-1) {
                return Ok(bstr.to_string());
            }
        }
    }
    // 2. ValuePattern (best for Edit boxes, omniboxes, inputs).
    if let Ok(val_pat) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
        if let Ok(bstr) = val_pat.CurrentValue() {
            return Ok(bstr.to_string());
        }
    }
    // 3. Fallback to CurrentName.
    Ok(el.CurrentName().map(|b| b.to_string()).unwrap_or_default())
}

unsafe fn reacquire_node_worker(
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    cache_req: &IUIAutomationCacheRequest,
    hint: &ElementLocatorHint,
    uia_calls: &AtomicU64,
) -> Result<Option<AxNode>> {
    let found = locate_live_element(
        automation,
        walker,
        cache_req,
        hint.window_id.as_deref(),
        hint.runtime_id.as_deref(),
        hint.automation_id.as_deref(),
        &hint.role,
        &hint.name,
        uia_calls,
    )?;
    let wid = hint.window_id.as_deref().unwrap_or("");
    Ok(found.map(|el| extract_cached_node(&el, hint.ref_id.clone(), 0, wid)))
}

unsafe fn close_window_pattern_worker(
    automation: &IUIAutomation,
    window_id: &str,
    uia_calls: &AtomicU64,
) -> Result<bool> {
    let hwnd = parse_hwnd(window_id)?;
    uia_calls.fetch_add(1, Ordering::SeqCst);
    let el = automation.ElementFromHandle(hwnd)?;
    if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationWindowPattern>(UIA_WindowPatternId) {
        if pat.Close().is_ok() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn parse_hwnd_raw(id: &str) -> Result<isize> {
    id.trim()
        .parse()
        .with_context(|| format!("invalid window handle id '{id}'"))
}

fn parse_hwnd(id: &str) -> Result<HWND> {
    Ok(HWND(parse_hwnd_raw(id)? as *mut core::ffi::c_void))
}

unsafe fn get_window_title_hwnd(hwnd: HWND) -> String {
    let mut title_buf = [0u16; 512];
    let len = GetWindowTextW(hwnd, &mut title_buf);
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&title_buf[..len as usize])
    }
}

unsafe fn query_process_name(pid: u32) -> String {
    if let Ok(proc_h) = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) {
        let mut name_buf = [0u16; 260];
        let n = GetModuleBaseNameW(proc_h, None, &mut name_buf);
        let _ = CloseHandle(proc_h);
        String::from_utf16_lossy(&name_buf[..n as usize])
    } else {
        String::new()
    }
}

struct EnumCtx {
    fg: HWND,
    windows: Vec<WindowInfo>,
}

fn list_windows_sync() -> Result<Vec<WindowInfo>> {
    unsafe {
        let mut ctx = EnumCtx {
            fg: GetForegroundWindow(),
            windows: Vec::new(),
        };
        let _ = EnumWindows(Some(enum_window_cb), LPARAM(&mut ctx as *mut _ as isize));
        Ok(ctx.windows)
    }
}

unsafe extern "system" fn enum_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }
    let mut title_buf = [0u16; 512];
    let len = GetWindowTextW(hwnd, &mut title_buf);
    if len == 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&title_buf[..len as usize]);
    let mut cls_buf = [0u16; 256];
    let cls_len = GetClassNameW(hwnd, &mut cls_buf);
    let class_name = String::from_utf16_lossy(&cls_buf[..cls_len.max(0) as usize]);

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let process_name = query_process_name(pid);

    let mut rc = RECT::default();
    let _ = GetWindowRect(hwnd, &mut rc);

    let ctx = &mut *(lparam.0 as *mut EnumCtx);
    ctx.windows.push(WindowInfo {
        id: (hwnd.0 as isize).to_string(),
        title,
        process_name,
        pid,
        class_name,
        is_foreground: hwnd == ctx.fg,
        is_minimized: IsIconic(hwnd).as_bool(),
        bounds: Rect {
            x: rc.left,
            y: rc.top,
            width: (rc.right - rc.left).max(0),
            height: (rc.bottom - rc.top).max(0),
        },
    });
    BOOL(1)
}

struct ComGuard;
impl ComGuard {
    fn init() -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() {
                return Err(anyhow!("CoInitializeEx failed: {hr:?}"));
            }
        }
        Ok(Self)
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn role_name(id: i32) -> &'static str {
    if id == UIA_ButtonControlTypeId.0 {
        "Button"
    } else if id == UIA_EditControlTypeId.0 {
        "Edit"
    } else if id == UIA_DocumentControlTypeId.0 {
        "Document"
    } else if id == UIA_HyperlinkControlTypeId.0 {
        "Link"
    } else if id == UIA_MenuItemControlTypeId.0 {
        "MenuItem"
    } else if id == UIA_TabItemControlTypeId.0 {
        "TabItem"
    } else if id == UIA_ListItemControlTypeId.0 {
        "ListItem"
    } else if id == UIA_TreeItemControlTypeId.0 {
        "TreeItem"
    } else if id == UIA_CheckBoxControlTypeId.0 {
        "CheckBox"
    } else if id == UIA_RadioButtonControlTypeId.0 {
        "RadioButton"
    } else if id == UIA_ComboBoxControlTypeId.0 {
        "ComboBox"
    } else {
        "Element"
    }
}

fn is_interactive_control(id: i32) -> bool {
    id == UIA_ButtonControlTypeId.0
        || id == UIA_EditControlTypeId.0
        || id == UIA_DocumentControlTypeId.0
        || id == UIA_HyperlinkControlTypeId.0
        || id == UIA_MenuItemControlTypeId.0
        || id == UIA_TabItemControlTypeId.0
        || id == UIA_ListItemControlTypeId.0
        || id == UIA_TreeItemControlTypeId.0
        || id == UIA_CheckBoxControlTypeId.0
        || id == UIA_RadioButtonControlTypeId.0
        || id == UIA_ComboBoxControlTypeId.0
}

fn send_mouse_click(x: i32, y: i32, action: ActionKind) -> Result<()> {
    unsafe {
        let _ = SetCursorPos(x, y);
        let (down, up) = if action == ActionKind::RightClick {
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        } else {
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        };
        let clicks = if action == ActionKind::DoubleClick { 2 } else { 1 };
        let mut inputs = Vec::with_capacity(clicks * 2);
        for _ in 0..clicks {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: down,
                        ..Default::default()
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: up,
                        ..Default::default()
                    },
                },
            });
        }
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        Ok(())
    }
}

fn send_scroll(delta_y: i32) -> Result<()> {
    unsafe {
        let inputs = [INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    mouseData: delta_y as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    ..Default::default()
                },
            },
        }];
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        Ok(())
    }
}

fn send_unicode_text(text: &str) -> Result<()> {
    let mut inputs = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    ..Default::default()
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        });
    }
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
    Ok(())
}

fn send_key_chord(keys: &str) -> Result<()> {
    let mut vks: Vec<VIRTUAL_KEY> = Vec::new();
    for part in keys.split('+').map(|s| s.trim().to_ascii_lowercase()) {
        let vk = match part.as_str() {
            "ctrl" | "control" => VK_CONTROL,
            "alt" => VK_MENU,
            "shift" => VK_SHIFT,
            "win" | "meta" | "super" => VK_LWIN,
            "enter" | "return" => VK_RETURN,
            "tab" => VK_TAB,
            "esc" | "escape" => VK_ESCAPE,
            "backspace" | "back" => VK_BACK,
            "delete" | "del" => VK_DELETE,
            "insert" | "ins" => VK_INSERT,
            "home" => VK_HOME,
            "end" => VK_END,
            "pageup" | "pgup" => VK_PRIOR,
            "pagedown" | "pgdn" => VK_NEXT,
            "up" => VK_UP,
            "down" => VK_DOWN,
            "left" => VK_LEFT,
            "right" => VK_RIGHT,
            "space" => VK_SPACE,
            "f1" => VK_F1,
            "f2" => VK_F2,
            "f3" => VK_F3,
            "f4" => VK_F4,
            "f5" => VK_F5,
            "f6" => VK_F6,
            "f7" => VK_F7,
            "f8" => VK_F8,
            "f9" => VK_F9,
            "f10" => VK_F10,
            "f11" => VK_F11,
            "f12" => VK_F12,
            s if s.len() == 1 => {
                let b = s.as_bytes()[0].to_ascii_uppercase();
                VIRTUAL_KEY(b as u16)
            }
            other => return Err(anyhow!("unsupported key token '{other}' in chord '{keys}'")),
        };
        vks.push(vk);
    }
    let mut inputs = Vec::with_capacity(vks.len() * 2);
    for vk in &vks {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: *vk,
                    ..Default::default()
                },
            },
        });
    }
    for vk in vks.iter().rev() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: *vk,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        });
    }
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
    Ok(())
}
