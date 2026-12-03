//! Windows system tray icon and context menu on a dedicated Win32 message thread.
//!
//! Running the tray on its own message-loop thread ensures menu interactions
//! and icon clicks stay responsive even when the main `eframe` window is hidden
//! in the tray. Menu item labels and checkmarks are synchronized on demand via
//! `PostThreadMessageW` with zero polling.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eframe::egui;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW, SetForegroundWindow,
    ShowWindow, TranslateMessage, MSG, PM_NOREMOVE, SW_RESTORE, SW_SHOW, WM_APP, WM_QUIT,
};

use crate::config::{Config, Language};
use crate::i18n;

const WM_TRAY_SYNC: u32 = WM_APP + 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    ToggleShowHide,
    ToggleClicking,
    ToggleJitter,
    ToggleRamp,
    ToggleHardMode,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraySnapshot {
    pub language: Language,
    pub active: bool,
    pub window_visible: bool,
    pub jitter_enabled: bool,
    pub ramp_enabled: bool,
    pub hard_mode: bool,
}

impl TraySnapshot {
    pub fn from_state(cfg: &Config, active: bool, window_visible: bool) -> Self {
        Self {
            language: cfg.language,
            active,
            window_visible,
            jitter_enabled: cfg.jitter_enabled,
            ramp_enabled: cfg.ramp_enabled,
            hard_mode: cfg.is_hard_mode(),
        }
    }
}

pub struct TrayManager {
    action_rx: Receiver<TrayAction>,
    sync_tx: Sender<TraySnapshot>,
    thread_id: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    last_snapshot: Option<TraySnapshot>,
}

impl TrayManager {
    pub fn start(
        initial: TraySnapshot,
        repaint_ctx: egui::Context,
        main_hwnd: isize,
    ) -> Option<Self> {
        let (action_tx, action_rx) = mpsc::channel::<TrayAction>();
        let (sync_tx, sync_rx) = mpsc::channel::<TraySnapshot>();
        let (ready_tx, ready_rx) = mpsc::channel::<u32>();

        let thread_id = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_stop = Arc::clone(&stop);
        let thread_tid = Arc::clone(&thread_id);

        let handle = thread::Builder::new()
            .name("mesclicker-tray".to_owned())
            .spawn(move || {
                tray_thread_main(
                    initial,
                    repaint_ctx,
                    main_hwnd,
                    action_tx,
                    sync_rx,
                    ready_tx,
                    thread_tid,
                    thread_stop,
                );
            })
            .map_err(|err| eprintln!("MesClicker: could not start tray thread: {err}"))
            .ok()?;

        let tid = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0);
        if tid == 0 {
            stop.store(true, Ordering::Release);
            let _ = handle.join();
            return None;
        }

        Some(Self {
            action_rx,
            sync_tx,
            thread_id,
            stop,
            handle: Some(handle),
            last_snapshot: Some(initial),
        })
    }

    pub fn try_recv_action(&self) -> Option<TrayAction> {
        self.action_rx.try_recv().ok()
    }

    pub fn sync(&mut self, snapshot: TraySnapshot) {
        if self.last_snapshot == Some(snapshot) {
            return;
        }
        self.last_snapshot = Some(snapshot);
        if self.sync_tx.send(snapshot).is_ok() {
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_TRAY_SYNC, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        let tid = self.thread_id.swap(0, Ordering::AcqRel);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TrayManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn load_tray_icon() -> Option<Icon> {
    const ICON_BYTES: &[u8] = include_bytes!("../assets/icon.ico");
    let dyn_img = image::load_from_memory_with_format(ICON_BYTES, image::ImageFormat::Ico).ok()?;
    let rgba = dyn_img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Icon::from_rgba(rgba.into_raw(), width, height).ok()
}

struct MenuItems {
    show_hide: MenuItem,
    toggle_click: MenuItem,
    jitter: CheckMenuItem,
    ramp: CheckMenuItem,
    hard_mode: CheckMenuItem,
    exit: MenuItem,
}

impl MenuItems {
    fn apply_snapshot(&self, snap: TraySnapshot) {
        let t = i18n::tr(snap.language);
        let show_label = if snap.window_visible {
            t.tray_hide
        } else {
            t.tray_show
        };
        self.show_hide.set_text(show_label);

        let click_label = if snap.active {
            t.tray_stop
        } else {
            t.tray_start
        };
        self.toggle_click.set_text(click_label);

        self.jitter.set_text(t.tray_jitter);
        self.jitter.set_checked(snap.jitter_enabled);

        self.ramp.set_text(t.tray_ramp);
        self.ramp.set_checked(snap.ramp_enabled);

        self.hard_mode.set_text(t.tray_hard_mode);
        self.hard_mode.set_checked(snap.hard_mode);

        self.exit.set_text(t.tray_exit);
    }
}

#[allow(clippy::too_many_arguments)]
fn tray_thread_main(
    initial: TraySnapshot,
    repaint_ctx: egui::Context,
    main_hwnd: isize,
    action_tx: Sender<TrayAction>,
    sync_rx: Receiver<TraySnapshot>,
    ready_tx: Sender<u32>,
    thread_id_out: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
) {
    let Some(icon) = load_tray_icon() else {
        eprintln!("MesClicker: could not decode tray icon");
        let _ = ready_tx.send(0);
        return;
    };

    let t = i18n::tr(initial.language);
    let show_hide = MenuItem::new(
        if initial.window_visible {
            t.tray_hide
        } else {
            t.tray_show
        },
        true,
        None,
    );
    let toggle_click = MenuItem::new(
        if initial.active {
            t.tray_stop
        } else {
            t.tray_start
        },
        true,
        None,
    );
    let jitter = CheckMenuItem::new(t.tray_jitter, true, initial.jitter_enabled, None);
    let ramp = CheckMenuItem::new(t.tray_ramp, true, initial.ramp_enabled, None);
    let hard_mode = CheckMenuItem::new(t.tray_hard_mode, true, initial.hard_mode, None);
    let exit = MenuItem::new(t.tray_exit, true, None);

    let menu = Menu::new();
    let _ = menu.append(&show_hide);
    let _ = menu.append(&toggle_click);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&jitter);
    let _ = menu.append(&ramp);
    let _ = menu.append(&hard_mode);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&exit);

    let items = MenuItems {
        show_hide,
        toggle_click,
        jitter,
        ramp,
        hard_mode,
        exit,
    };

    let tray = match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("MesClicker")
        .with_icon(icon)
        .with_menu_on_left_click(false)
        .build()
    {
        Ok(tray) => tray,
        Err(err) => {
            eprintln!("MesClicker: failed to build tray icon: {err}");
            let _ = ready_tx.send(0);
            return;
        }
    };

    let tid = unsafe { GetCurrentThreadId() };
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    thread_id_out.store(tid, Ordering::Release);
    let _ = ready_tx.send(tid);

    let mut last_snap = initial;

    while !stop.load(Ordering::Acquire) {
        let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if res.0 <= 0 {
            break;
        }

        if msg.message == WM_TRAY_SYNC {
            while let Ok(next) = sync_rx.try_recv() {
                last_snap = next;
                items.apply_snapshot(next);
                let tooltip = if next.active {
                    "MesClicker — ACTIVE"
                } else {
                    "MesClicker"
                };
                let _ = tray.set_tooltip(Some(tooltip));
            }
            continue;
        }

        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            let should_open = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if should_open {
                bring_window_to_front(main_hwnd);
                let _ = action_tx.send(TrayAction::ShowWindow);
                repaint_ctx.request_repaint();
            }
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if let Some(action) = map_menu_id(event.id(), &items) {
                if matches!(action, TrayAction::ShowWindow)
                    || (matches!(action, TrayAction::ToggleShowHide) && !last_snap.window_visible)
                {
                    bring_window_to_front(main_hwnd);
                }
                let _ = action_tx.send(action);
                repaint_ctx.request_repaint();
            }
        }
    }

    drop(tray);
}

fn map_menu_id(id: &MenuId, items: &MenuItems) -> Option<TrayAction> {
    if id == items.show_hide.id() {
        Some(TrayAction::ToggleShowHide)
    } else if id == items.toggle_click.id() {
        Some(TrayAction::ToggleClicking)
    } else if id == items.jitter.id() {
        Some(TrayAction::ToggleJitter)
    } else if id == items.ramp.id() {
        Some(TrayAction::ToggleRamp)
    } else if id == items.hard_mode.id() {
        Some(TrayAction::ToggleHardMode)
    } else if id == items.exit.id() {
        Some(TrayAction::Exit)
    } else {
        None
    }
}

fn bring_window_to_front(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}
