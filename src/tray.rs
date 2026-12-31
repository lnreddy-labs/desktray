//! Optional native system tray icon (no application window, zero focus stealing).
//!
//! Programmatic 32x32 RGBA badges mirror VoxTray & FrameTray:
//! - Slate   = Idle
//! - Cyan    = Acting
//! - Amber   = Waiting for Approval
//! - Crimson = Halted (Kill Switch)

use anyhow::Result;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tokio::runtime::Handle;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

use crate::engine::DeskTrayEngine;
use crate::models::{DaemonActivity, DaemonEvent, SafetyMode};

enum UserEvent {
    Activity(DaemonActivity),
    Quit,
}

pub fn run_tray_loop(engine: DeskTrayEngine, rt: Handle) -> Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let menu = Menu::new();
    let status_item = MenuItem::new("DeskTray · Idle", false, None);
    let mode_observe = MenuItem::new("Mode: Observe (Read-Only)", true, None);
    let mode_confirm = MenuItem::new("Mode: Confirm (Default)", true, None);
    let mode_execute = MenuItem::new("Mode: Execute", true, None);
    let abort_item = MenuItem::new("Abort / Kill Switch (Ctrl+Shift+F12)", true, None);
    let reset_item = MenuItem::new("Resume (Clear Halt)", true, None);
    let quit_item = MenuItem::new("Quit DeskTray", true, None);

    menu.append(&status_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&mode_observe)?;
    menu.append(&mode_confirm)?;
    menu.append(&mode_execute)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&abort_item)?;
    menu.append(&reset_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&quit_item)?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("DeskTray — Local Desktop & CDP Actuation Daemon")
        .with_icon(build_badge_icon(DaemonActivity::Idle)?)
        .build()?;

    let id_observe = mode_observe.id().clone();
    let id_confirm = mode_confirm.id().clone();
    let id_execute = mode_execute.id().clone();
    let id_abort = abort_item.id().clone();
    let id_reset = reset_item.id().clone();
    let id_quit = quit_item.id().clone();

    let mut rx = engine.events().subscribe();
    let proxy_ev = proxy.clone();
    rt.spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let DaemonEvent::ActivityChanged { activity, .. } = ev {
                let _ = proxy_ev.send_event(UserEvent::Activity(activity));
            }
        }
    });

    let menu_rx = MenuEvent::receiver();
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        while let Ok(menu_ev) = menu_rx.try_recv() {
            let id = menu_ev.id;
            if id == id_observe {
                let eng = engine.clone();
                rt.spawn(async move {
                    eng.set_safety_mode(SafetyMode::Observe).await;
                });
            } else if id == id_confirm {
                let eng = engine.clone();
                rt.spawn(async move {
                    eng.set_safety_mode(SafetyMode::Confirm).await;
                });
            } else if id == id_execute {
                let eng = engine.clone();
                rt.spawn(async move {
                    eng.set_safety_mode(SafetyMode::Execute).await;
                });
            } else if id == id_abort {
                let eng = engine.clone();
                rt.spawn(async move {
                    eng.trigger_kill_switch("tray abort clicked").await;
                });
            } else if id == id_reset {
                let eng = engine.clone();
                rt.spawn(async move {
                    eng.reset_kill_switch().await;
                });
            } else if id == id_quit {
                let _ = proxy.send_event(UserEvent::Quit);
            }
        }

        if let tao::event::Event::UserEvent(user_ev) = event {
            match user_ev {
                UserEvent::Activity(activity) => {
                    let label = match activity {
                        DaemonActivity::Idle => "DeskTray · Idle",
                        DaemonActivity::Acting => "DeskTray · Acting",
                        DaemonActivity::WaitingApproval => "DeskTray · Waiting Approval",
                        DaemonActivity::Halted => "DeskTray · HALTED",
                    };
                    status_item.set_text(label);
                    if let Ok(icon) = build_badge_icon(activity) {
                        let _ = tray.set_icon(Some(icon));
                    }
                }
                UserEvent::Quit => {
                    *control_flow = ControlFlow::Exit;
                }
            }
        }
    });
}

fn build_badge_icon(activity: DaemonActivity) -> Result<Icon> {
    let size: u32 = 32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let (r, g, b) = match activity {
        DaemonActivity::Idle => (100, 116, 139),            // Slate
        DaemonActivity::Acting => (6, 182, 212),            // Cyan
        DaemonActivity::WaitingApproval => (245, 158, 11),  // Amber
        DaemonActivity::Halted => (220, 38, 38),            // Crimson
    };
    let cx = 15.5_f32;
    let cy = 15.5_f32;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * size + x) * 4) as usize;
            if dist <= 13.0 {
                // Dark border ring for high contrast on light/dark taskbars.
                if dist >= 10.5 {
                    rgba[idx] = 15;
                    rgba[idx + 1] = 23;
                    rgba[idx + 2] = 42;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = r;
                    rgba[idx + 1] = g;
                    rgba[idx + 2] = b;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    Ok(Icon::from_rgba(rgba, size, size)?)
}
