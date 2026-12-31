//! Native Windows backend using UI Automation 3 (`IUIAutomation`), Win32 `SendInput`,
//! `ShellExecuteW`, and `RegisterHotKey` for the global kill switch.

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use windows::core::{BSTR, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::ProcessStatus::GetModuleBaseNameW;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_HyperlinkControlTypeId, UIA_InvokePatternId,
    UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId,
    UIA_TabItemControlTypeId, UIA_TreeItemControlTypeId, UIA_ValuePatternId,
    UIA_ValueValuePropertyId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, SendInput, SetFocus, HOT_KEY_MODIFIERS, INPUT, INPUT_0, INPUT_KEYBOARD,
    INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
    VK_BACK, VK_CONTROL, VK_ESCAPE, VK_F1, VK_F10, VK_F11, VK_F12, VK_F2, VK_F3, VK_F4, VK_F5,
    VK_F6, VK_F7, VK_F8, VK_F9, VK_LWIN, VK_MENU, VK_PAUSE, VK_RETURN, VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetMessageW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW, SetCursorPos,
    SetForegroundWindow, ShowWindow, MSG, SW_RESTORE, SW_SHOWNORMAL, WM_CLOSE, WM_HOTKEY,
};

use crate::models::{ActionKind, AxNode, AxSnapshot, Rect, RefScope, WindowInfo};
use crate::platform::{compute_tree_hash, DesktopBackend};

const KILL_SWITCH_HOTKEY_ID: i32 = 0xD75A;

pub struct WindowsBackend;

impl WindowsBackend {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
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
        tracing::warn!(
            "invalid kill-switch hotkey '{label}' (try e.g. 'Ctrl+Shift+F12')"
        );
        return;
    };
    std::thread::spawn(move || unsafe {
        if let Err(err) =
            RegisterHotKey(HWND::default(), KILL_SWITCH_HOTKEY_ID, mods | MOD_NOREPEAT, vk.0 as u32)
        {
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
        let win_id = window_id.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            capture_ax_tree_sync(win_id.as_deref(), max_nodes, max_depth)
        })
        .await
        .context("capture_ax_tree task panicked")?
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
        let node_clone = node.clone();
        let text_owned = text.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            act_on_node_sync(action, &node_clone, text_owned.as_deref(), delta_y)
        })
        .await
        .context("act_on_node task panicked")?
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
                return Err(anyhow!("ShellExecuteW failed launching '{app_s}' (code {})", res.0 as isize));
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
    let process_name = if let Ok(proc_h) = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) {
        let mut name_buf = [0u16; 260];
        let n = GetModuleBaseNameW(proc_h, None, &mut name_buf);
        String::from_utf16_lossy(&name_buf[..n as usize])
    } else {
        String::new()
    };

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

fn capture_ax_tree_sync(
    window_id: Option<&str>,
    max_nodes: usize,
    max_depth: usize,
) -> Result<AxSnapshot> {
    let _com = ComGuard::init()?;
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .context("failed to instantiate CUIAutomation")?;
        let hwnd = match window_id {
            Some(id) => parse_hwnd(id)?,
            None => GetForegroundWindow(),
        };
        if hwnd.0.is_null() {
            return Err(anyhow!("no foreground window available"));
        }
        let root = automation
            .ElementFromHandle(hwnd)
            .context("ElementFromHandle failed")?;
        let walker = automation
            .ControlViewWalker()
            .context("ControlViewWalker failed")?;
        let title = root
            .CurrentName()
            .map(|b| b.to_string())
            .unwrap_or_default();

        let mut nodes = Vec::new();
        let mut truncated = false;
        walk_uia(&walker, &root, 0, max_depth, max_nodes, &mut nodes, &mut truncated);
        let tree_hash = compute_tree_hash(&nodes);

        Ok(AxSnapshot {
            snapshot_id: Uuid::new_v4().to_string(),
            scope: RefScope::Desktop,
            target_id: (hwnd.0 as isize).to_string(),
            title,
            captured_at: Utc::now(),
            tree_hash,
            truncated,
            nodes,
        })
    }
}

unsafe fn walk_uia(
    walker: &IUIAutomationTreeWalker,
    elem: &IUIAutomationElement,
    depth: usize,
    max_depth: usize,
    max_nodes: usize,
    out: &mut Vec<AxNode>,
    truncated: &mut bool,
) {
    if out.len() >= max_nodes {
        *truncated = true;
        return;
    }
    let ctrl_type = elem.CurrentControlType().unwrap_or_default();
    let role = role_name(ctrl_type.0);
    let interactive = is_interactive_control(ctrl_type.0);
    let name = elem.CurrentName().map(|b| b.to_string()).unwrap_or_default();
    let auto_id = elem
        .CurrentAutomationId()
        .map(|b| b.to_string())
        .ok()
        .filter(|s| !s.is_empty());

    // Keep interactive controls and named structural elements for compact token usage.
    if interactive || (!name.trim().is_empty() && depth <= 2) {
        let value = elem
            .GetCurrentPropertyValue(UIA_ValueValuePropertyId)
            .ok()
            .and_then(|v| {
                let s = v.to_string();
                if s.is_empty() { None } else { Some(s) }
            });
        let rc = elem.CurrentBoundingRectangle().ok().map(|r| Rect {
            x: r.left,
            y: r.top,
            width: (r.right - r.left).max(0),
            height: (r.bottom - r.top).max(0),
        });
        let enabled = elem.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let focused = elem
            .CurrentHasKeyboardFocus()
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let ref_id = format!("@e{}", out.len() + 1);
        out.push(AxNode {
            ref_id,
            scope: RefScope::Desktop,
            role: role.to_string(),
            name,
            value,
            automation_id: auto_id,
            enabled,
            focused,
            interactive,
            depth,
            bounds: rc,
            backend_id: None,
        });
    }

    if depth >= max_depth {
        return;
    }
    let mut child = walker.GetFirstChildElement(elem).ok();
    while let Some(c) = child {
        walk_uia(walker, &c, depth + 1, max_depth, max_nodes, out, truncated);
        if *truncated {
            break;
        }
        child = walker.GetNextSiblingElement(&c).ok();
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

fn act_on_node_sync(
    action: ActionKind,
    node: &AxNode,
    text: Option<&str>,
    delta_y: Option<i32>,
) -> Result<()> {
    match action {
        ActionKind::Click | ActionKind::DoubleClick | ActionKind::RightClick | ActionKind::Invoke => {
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                return send_mouse_click(cx, cy, action);
            }
            if action == ActionKind::Invoke {
                let _com = ComGuard::init()?;
                unsafe {
                    let automation: IUIAutomation =
                        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                    let fg = automation.ElementFromHandle(GetForegroundWindow())?;
                    if let Ok(pat) = fg.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                        pat.Invoke()?;
                        return Ok(());
                    }
                }
            }
            Err(anyhow!("node '{}' has no bounding rectangle", node.ref_id))
        }
        ActionKind::TypeText | ActionKind::SetValue => {
            let value = text.unwrap_or_default();
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                send_mouse_click(cx, cy, ActionKind::Click)?;
            }
            if action == ActionKind::SetValue {
                let _com = ComGuard::init()?;
                unsafe {
                    let automation: IUIAutomation =
                        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                    if let Ok(focused) = automation.GetFocusedElement() {
                        if let Ok(pat) =
                            focused.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        {
                            pat.SetValue(&BSTR::from(value))?;
                            return Ok(());
                        }
                    }
                }
            }
            send_unicode_text(value)
        }
        ActionKind::Focus => {
            if let Some(bounds) = node.bounds {
                let (cx, cy) = bounds.center();
                return send_mouse_click(cx, cy, ActionKind::Click);
            }
            Ok(())
        }
        ActionKind::Scroll => send_scroll(delta_y.unwrap_or(-240)),
        other => Err(anyhow!("unsupported node action: {}", other.as_str())),
    }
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
            "space" => VK_SPACE,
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
