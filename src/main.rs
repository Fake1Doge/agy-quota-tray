#![windows_subsystem = "windows"]

mod icon;
mod popup;
mod quota;
mod tray;

use std::collections::VecDeque;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use tray_icon::menu::{MenuEvent};
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostQuitMessage, TranslateMessage,
};

use popup::{PopupWindow, WM_APP_WAKE, post_wake};
use quota::{PollCmd, QuotaSnapshot, spawn_poller};
use tray::TrayController;

enum AppEvent {
    Quota(QuotaSnapshot),
    Tray(TrayIconEvent),
    Menu(MenuEvent),
}

struct DemoConfig {
    five_hour_pct: f32,
    weekly_pct: f32,
    stale: bool,
}

fn parse_demo_args() -> Option<DemoConfig> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.iter().any(|a| a == "--demo") {
        return None;
    }

    let stale = args.iter().any(|a| a == "--stale");
    let nums: Vec<f32> = args
        .iter()
        .filter_map(|a| a.parse::<f32>().ok())
        .collect();

    let five_hour_pct = nums.first().copied().unwrap_or(72.0);
    let weekly_pct = nums.get(1).copied().unwrap_or(40.0);

    Some(DemoConfig {
        five_hour_pct,
        weekly_pct,
        stale,
    })
}

fn acquire_single_instance_mutex() -> Option<HANDLE> {
    let name: Vec<u16> = "Local\\AgyQuotaTraySingleInstance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        return None;
    }
    Some(handle)
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let demo = parse_demo_args();
    // Allow launching a --demo preview even if the live tray app is already running.
    let _instance_mutex = if demo.is_none() {
        let Some(handle) = acquire_single_instance_mutex() else {
            return;
        };
        Some(handle)
    } else {
        None
    };

    let mut current_snapshot = match &demo {
        Some(cfg) => QuotaSnapshot::demo(cfg.five_hour_pct, cfg.weekly_pct, cfg.stale),
        None => QuotaSnapshot::initial_loading(),
    };

    let popup = match PopupWindow::new(current_snapshot.clone()) {
        Ok(p) => p,
        Err(_) => return,
    };
    let wake_handle = popup.wake_handle();

    let events: Arc<Mutex<VecDeque<AppEvent>>> = Arc::new(Mutex::new(VecDeque::new()));

    {
        let queue = Arc::clone(&events);
        TrayIconEvent::set_event_handler(Some(move |ev| {
            if let Ok(mut q) = queue.lock() {
                q.push_back(AppEvent::Tray(ev));
            }
            post_wake(wake_handle);
        }));
    }

    {
        let queue = Arc::clone(&events);
        MenuEvent::set_event_handler(Some(Arc::new(move |ev| {
            if let Ok(mut q) = queue.lock() {
                q.push_back(AppEvent::Menu(ev));
            }
            post_wake(wake_handle);
        })));
    }

    let mut tray = match TrayController::new(&current_snapshot) {
        Ok(t) => Some(t),
        Err(_) => return,
    };

    let (poller_tx, poller_handle) = if demo.is_none() {
        let queue = Arc::clone(&events);
        let (tx, handle) = spawn_poller(move |snapshot| {
            if let Ok(mut q) = queue.lock() {
                q.push_back(AppEvent::Quota(snapshot));
            }
            post_wake(wake_handle);
        });
        (Some(tx), Some(handle))
    } else {
        (None, None)
    };

    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }

        if msg.message == WM_APP_WAKE {
            let batch: Vec<AppEvent> = events
                .lock()
                .map(|mut q| q.drain(..).collect())
                .unwrap_or_default();

            for event in batch {
                match event {
                    AppEvent::Quota(snapshot) => {
                        current_snapshot = snapshot;
                        if let Some(t) = tray.as_ref() {
                            t.update(&current_snapshot);
                        }
                        popup.update_snapshot(current_snapshot.clone());
                    }
                    AppEvent::Tray(TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        position,
                        ..
                    }) => {
                        popup.toggle_at(
                            position.x.round() as i32,
                            position.y.round() as i32,
                            &current_snapshot,
                        );
                    }
                    AppEvent::Tray(_) => {}
                    AppEvent::Menu(menu_ev) => {
                        let Some(t) = tray.as_ref() else {
                            continue;
                        };
                        if menu_ev.id == *t.refresh_id() {
                            if let Some(tx) = poller_tx.as_ref() {
                                let _ = tx.send(PollCmd::Refresh);
                            }
                        } else if menu_ev.id == *t.quit_id() {
                            popup.hide();
                            if let Some(tx) = poller_tx.as_ref() {
                                let _ = tx.send(PollCmd::Shutdown);
                            }
                            // Drop tray icon immediately to prevent a ghost icon.
                            tray.take();
                            unsafe {
                                PostQuitMessage(0);
                            }
                        }
                    }
                }
            }
            continue;
        }

        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Some(tx) = poller_tx {
        let _ = tx.send(PollCmd::Shutdown);
    }
    drop(tray);
    drop(popup);
    if let Some(handle) = poller_handle {
        // Do not block exit indefinitely if `agy` is mid-request; it has a 15s cap.
        let _ = handle;
    }
    if let Some(mutex) = _instance_mutex {
        unsafe {
            CloseHandle(mutex);
        }
    }
}
