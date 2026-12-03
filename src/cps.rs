//! Real-time CPS counter and physical mouse button state tracker via `WH_MOUSE_LL`.
//!
//! `WH_MOUSE_LL` runs on its own thread with a normal message loop. The hook
//! procedure never waits for a lock: it pushes timestamps with `try_lock`,
//! updates lock-free `AtomicBool` physical mouse button flags whenever
//! `LLMHF_INJECTED == 0`, and optionally suppresses assigned side buttons
//! (`MB4`/`MB5`) from propagating to browsers or games.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, LLMHF_INJECTED, MSG,
    MSLLHOOKSTRUCT, PM_NOREMOVE, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    XBUTTON1, XBUTTON2,
};

const CPS_WINDOW: Duration = Duration::from_secs(1);
const MAX_SAMPLES: usize = 65536;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CpsReading {
    pub left: f64,
    pub right: f64,
}

impl CpsReading {
    pub fn total(self) -> f64 {
        self.left + self.right
    }
}

/// Physical (non-injected) state of the 5 standard mouse buttons.
#[derive(Debug, Default)]
pub struct PhysicalMouseState {
    lmb: AtomicBool,
    rmb: AtomicBool,
    mmb: AtomicBool,
    mb4: AtomicBool,
    mb5: AtomicBool,
}

impl PhysicalMouseState {
    /// Returns `Some(is_down)` if `vk` corresponds to one of the 5 tracked
    /// mouse buttons (`0x01`, `0x02`, `0x04`, `0x05`, `0x06`), or `None` for
    /// non-mouse virtual-key codes.
    pub fn is_down(&self, vk: u16) -> Option<bool> {
        match vk {
            0x01 => Some(self.lmb.load(Ordering::Acquire)),
            0x02 => Some(self.rmb.load(Ordering::Acquire)),
            0x04 => Some(self.mmb.load(Ordering::Acquire)),
            0x05 => Some(self.mb4.load(Ordering::Acquire)),
            0x06 => Some(self.mb5.load(Ordering::Acquire)),
            _ => None,
        }
    }

    fn set(&self, vk: u16, down: bool) {
        match vk {
            0x01 => self.lmb.store(down, Ordering::Release),
            0x02 => self.rmb.store(down, Ordering::Release),
            0x04 => self.mmb.store(down, Ordering::Release),
            0x05 => self.mb4.store(down, Ordering::Release),
            0x06 => self.mb5.store(down, Ordering::Release),
            _ => {}
        }
    }
}

struct CpsInner {
    left: Mutex<VecDeque<Instant>>,
    right: Mutex<VecDeque<Instant>>,
    mouse: Arc<PhysicalMouseState>,
    blocked_side_vk: AtomicU16,
}

impl Default for CpsInner {
    fn default() -> Self {
        Self {
            left: Mutex::new(VecDeque::with_capacity(2048)),
            right: Mutex::new(VecDeque::with_capacity(2048)),
            mouse: Arc::new(PhysicalMouseState::default()),
            blocked_side_vk: AtomicU16::new(0),
        }
    }
}

/// The low-level hook callback has no user-data parameter, so the active
/// state is published here once for the lifetime of the process.
static HOOK_STATE: OnceLock<Arc<CpsInner>> = OnceLock::new();

pub struct CpsCounter {
    inner: Arc<CpsInner>,
    stop: Arc<AtomicBool>,
    thread_id: u32,
    hook_thread: Option<JoinHandle<()>>,
}

impl CpsCounter {
    pub fn new() -> Self {
        let candidate = Arc::new(CpsInner::default());

        if HOOK_STATE.set(Arc::clone(&candidate)).is_err() {
            let inner = HOOK_STATE.get().map(Arc::clone).unwrap_or(candidate);

            return Self {
                inner,
                stop: Arc::new(AtomicBool::new(false)),
                thread_id: 0,
                hook_thread: None,
            };
        }

        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<u32>();

        let thread_inner = Arc::clone(&candidate);
        let thread_stop = Arc::clone(&stop);

        let hook_thread = thread::Builder::new()
            .name("mesclicker-cps-hook".to_owned())
            .spawn(move || hook_thread_main(thread_inner, thread_stop, ready_tx))
            .map_err(|err| eprintln!("MesClicker: could not start CPS hook thread: {err}"))
            .ok();

        let thread_id = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0);

        Self {
            inner: candidate,
            stop,
            thread_id,
            hook_thread,
        }
    }

    pub fn mouse_state(&self) -> Arc<PhysicalMouseState> {
        Arc::clone(&self.inner.mouse)
    }

    /// Configures which side mouse button (`0x05` MB4 or `0x06` MB5) should be
    /// suppressed from propagating to other applications. Pass `None` to disable.
    pub fn set_blocked_side_vk(&self, vk: Option<u16>) {
        let filtered = match vk {
            Some(0x05) => 0x05,
            Some(0x06) => 0x06,
            _ => 0,
        };
        self.inner
            .blocked_side_vk
            .store(filtered, Ordering::Release);
    }

    /// Returns clicks per second for the last full second, for both buttons.
    ///
    /// The hook sees both physical and `SendInput`-injected clicks, so this
    /// includes manual clicks and clicks produced by the engine.
    pub fn current(&self) -> CpsReading {
        let now = Instant::now();

        CpsReading {
            left: recent_count(&self.inner.left, now),
            right: recent_count(&self.inner.right, now),
        }
    }

    /// Signals the mouse-hook message loop to quit and joins its thread.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);

        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            self.thread_id = 0;
        }

        if let Some(handle) = self.hook_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CpsCounter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn hook_thread_main(inner: Arc<CpsInner>, stop: Arc<AtomicBool>, ready: mpsc::Sender<u32>) {
    let module = unsafe { GetModuleHandleW(None) }.ok();
    let instance = module.map(|handle| HINSTANCE(handle.0));

    let hook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), instance, 0) } {
        Ok(hook) => hook,
        Err(err) => {
            eprintln!("MesClicker: could not install low-level mouse hook: {err}");
            let _ = ready.send(0);
            return;
        }
    };

    let thread_id = unsafe { GetCurrentThreadId() };

    let mut message = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
    }
    let _ = ready.send(thread_id);

    while !stop.load(Ordering::Acquire) {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }

        unsafe {
            let _ = TranslateMessage(&message);
            let _ = DispatchMessageW(&message);
        }
    }

    unsafe {
        let _ = UnhookWindowsHookEx(hook);
    }

    drop(inner);
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        if let Some(inner) = HOOK_STATE.get() {
            let msg = wparam.0 as u32;
            let now = Instant::now();

            match msg {
                WM_LBUTTONDOWN => push_sample(&inner.left, now),
                WM_RBUTTONDOWN => push_sample(&inner.right, now),
                _ => {}
            }

            if lparam.0 != 0 {
                let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
                let is_physical = (info.flags & LLMHF_INJECTED) == 0;

                if is_physical {
                    match msg {
                        WM_LBUTTONDOWN => inner.mouse.set(0x01, true),
                        WM_LBUTTONUP => inner.mouse.set(0x01, false),
                        WM_RBUTTONDOWN => inner.mouse.set(0x02, true),
                        WM_RBUTTONUP => inner.mouse.set(0x02, false),
                        WM_MBUTTONDOWN => inner.mouse.set(0x04, true),
                        WM_MBUTTONUP => inner.mouse.set(0x04, false),
                        WM_XBUTTONDOWN | WM_XBUTTONUP => {
                            let xbutton = ((info.mouseData >> 16) & 0xFFFF) as u16;
                            let vk = match xbutton {
                                XBUTTON1 => Some(0x05u16),
                                XBUTTON2 => Some(0x06u16),
                                _ => None,
                            };

                            if let Some(vk) = vk {
                                inner.mouse.set(vk, msg == WM_XBUTTONDOWN);
                                if inner.blocked_side_vk.load(Ordering::Acquire) == vk {
                                    return LRESULT(1);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn push_sample(queue: &Mutex<VecDeque<Instant>>, now: Instant) {
    if let Ok(mut queue) = queue.try_lock() {
        if queue.len() >= MAX_SAMPLES {
            queue.pop_front();
        }
        queue.push_back(now);
    }
}

fn recent_count(queue: &Mutex<VecDeque<Instant>>, now: Instant) -> f64 {
    let mut queue = queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    while let Some(&front) = queue.front() {
        if now.saturating_duration_since(front) > CPS_WINDOW {
            queue.pop_front();
        } else {
            break;
        }
    }

    queue.len() as f64
}
