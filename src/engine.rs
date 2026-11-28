//! Clicking engine, hotkey monitor and WinAPI input backend.
//!
//! The worker thread blocks on a `Condvar` whenever the clicker is idle, so an
//! inactive MesClicker uses no measurable CPU for clicking. A separate,
//! low-frequency hotkey thread polls `GetAsyncKeyState` because mouse side
//! buttons cannot be registered with `RegisterHotKey`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::distr::Distribution;
use rand::{Rng, RngExt};
use rand_distr::Normal;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, XBUTTON1, XBUTTON2,
};

use crate::config::{ClickButton, ClickMode, Config};
use crate::cps::PhysicalMouseState;

/// Owns the worker and hotkey threads.
pub struct Engine {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    hotkeys: Option<JoinHandle<()>>,
}

struct Shared {
    config: Arc<Mutex<Config>>,
    mouse: Arc<PhysicalMouseState>,
    active: AtomicBool,
    paused_for_bind: AtomicBool,
    shutdown: AtomicBool,
    limit_reached: AtomicBool,
    clicks: AtomicU64,
    wait_lock: Mutex<()>,
    wait_cv: Condvar,
    wake_ui: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Engine {
    pub fn new(config: Arc<Mutex<Config>>, mouse: Arc<PhysicalMouseState>) -> Self {
        let shared = Arc::new(Shared {
            config,
            mouse,
            active: AtomicBool::new(false),
            paused_for_bind: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            limit_reached: AtomicBool::new(false),
            clicks: AtomicU64::new(0),
            wait_lock: Mutex::new(()),
            wait_cv: Condvar::new(),
            wake_ui: Mutex::new(None),
        });

        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("mesclicker-engine".to_owned())
            .spawn(move || worker_loop(worker_shared))
            .map_err(|err| eprintln!("MesClicker: could not start click worker: {err}"))
            .ok();

        let hotkey_shared = Arc::clone(&shared);
        let hotkeys = thread::Builder::new()
            .name("mesclicker-hotkeys".to_owned())
            .spawn(move || hotkey_loop(hotkey_shared))
            .map_err(|err| eprintln!("MesClicker: could not start hotkey monitor: {err}"))
            .ok();

        Self {
            shared,
            worker,
            hotkeys,
        }
    }

    pub fn set_active(&self, active: bool) {
        if active {
            self.shared.activate();
        } else {
            self.shared.deactivate();
        }
    }

    pub fn toggle(&self) {
        if self.is_active() {
            self.set_active(false);
        } else {
            self.set_active(true);
        }
    }

    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::Acquire)
    }

    pub fn clicks_done(&self) -> u64 {
        self.shared.clicks.load(Ordering::Relaxed)
    }

    pub fn click_limit_reached(&self) -> bool {
        self.shared.limit_reached.load(Ordering::Acquire)
    }

    /// Temporarily pauses clicking and hotkey triggers while the UI is
    /// listening for a new hotkey bind.
    pub fn set_listening_for_bind(&self, listening: bool) {
        self.shared
            .paused_for_bind
            .store(listening, Ordering::Release);
    }

    /// Registers a lightweight callback invoked when engine active/limit state
    /// changes from a background thread so the UI can repaint on demand.
    pub fn set_wake_callback(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut slot) = self.shared.wake_ui.lock() {
            *slot = Some(callback);
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Hold the wait mutex while changing the predicate and notifying. This
        // prevents a lost wakeup if the worker is between checking `active` and
        // entering `Condvar::wait`.
        {
            let _guard = self
                .shared
                .wait_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.shared.shutdown.store(true, Ordering::Release);
            self.shared.active.store(false, Ordering::Release);
            self.shared.wait_cv.notify_all();
        }

        if let Some(handle) = self.hotkeys.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Shared {
    fn config_snapshot(&self) -> Config {
        let mut config = self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        config.sanitize();
        config
    }

    fn activate(&self) {
        self.clicks.store(0, Ordering::Relaxed);
        self.limit_reached.store(false, Ordering::Release);

        {
            let _guard = self
                .wait_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.active.store(true, Ordering::Release);
            self.wait_cv.notify_all();
        }
        self.notify_ui();
    }

    fn deactivate(&self) {
        {
            let _guard = self
                .wait_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.active.store(false, Ordering::Release);
            self.wait_cv.notify_all();
        }
        self.notify_ui();
    }

    fn stop_due_to_limit(&self) {
        self.limit_reached.store(true, Ordering::Release);
        self.deactivate();
    }

    fn notify_ui(&self) {
        if let Ok(slot) = self.wake_ui.lock() {
            if let Some(callback) = slot.as_ref() {
                callback();
            }
        }
    }
}

fn worker_loop(shared: Arc<Shared>) {
    loop {
        {
            let mut guard = shared
                .wait_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            while !shared.active.load(Ordering::Acquire) && !shared.shutdown.load(Ordering::Acquire)
            {
                guard = shared
                    .wait_cv
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }

        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }

        run_click_session(&shared);
    }
}

fn hotkey_loop(shared: Arc<Shared>) {
    let mut was_down = false;
    let mut last_vk: Option<u16> = None;
    let mut was_paused = false;

    while !shared.shutdown.load(Ordering::Acquire) {
        if shared.paused_for_bind.load(Ordering::Acquire) {
            was_paused = true;
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        let config = shared.config_snapshot();
        let vk = config.hotkey.map(|hk| hk.0);
        let down = vk.is_some_and(|code| is_hotkey_down(code, &shared.mouse));

        // Avoid a false rising edge when the user changes or finishes capturing a bind.
        if vk != last_vk || was_paused {
            was_down = down;
            last_vk = vk;
            was_paused = false;
        }

        if vk.is_some() {
            match config.mode {
                ClickMode::Toggle => {
                    if down && !was_down {
                        if shared.active.load(Ordering::Acquire) {
                            shared.deactivate();
                        } else {
                            shared.activate();
                        }
                    }
                }
                ClickMode::Hold => {
                    if down {
                        if !shared.active.load(Ordering::Acquire)
                            && !shared.limit_reached.load(Ordering::Acquire)
                        {
                            shared.activate();
                        }
                    } else {
                        if shared.active.load(Ordering::Acquire) {
                            shared.deactivate();
                        }
                        shared.limit_reached.store(false, Ordering::Release);
                    }
                }
            }
        } else if config.mode == ClickMode::Hold && shared.active.load(Ordering::Acquire) {
            shared.deactivate();
        }

        was_down = down;
        let sleep_ms = if vk.is_none() && !shared.active.load(Ordering::Acquire) {
            50
        } else {
            10
        };
        thread::sleep(Duration::from_millis(sleep_ms));
    }
}

fn run_click_session(shared: &Shared) {
    let mut rng = rand::rng();

    while shared.active.load(Ordering::Acquire) && !shared.shutdown.load(Ordering::Acquire) {
        let config = shared.config_snapshot();

        if shared.paused_for_bind.load(Ordering::Acquire)
            || (config.disable_in_own_window && own_window_is_foreground())
        {
            if !sleep_interruptible(shared, Duration::from_millis(10)) {
                break;
            }
            continue;
        }

        if limit_reached(&config, shared) {
            shared.stop_due_to_limit();
            break;
        }

        if config.turbo_enabled {
            run_turbo_session(shared);
            continue;
        }

        if config.spike_enabled && rng.random_bool(config.spike_chance.clamp(0.0, 1.0)) {
            let pause_ms = uniform(&mut rng, config.spike_min_ms, config.spike_max_ms).max(0.0);
            if !sleep_interruptible(shared, Duration::from_secs_f64(pause_ms / 1000.0)) {
                break;
            }
        }

        // Measure the click cycle after any human-like spike pause so the
        // hesitation is not absorbed into the normal inter-click interval.
        let cycle_start = Instant::now();
        let cps = sample_cps(&config, &mut rng);
        let interval = Duration::from_secs_f64(1.0 / cps);

        let duty = uniform(&mut rng, config.duty_min, config.duty_max).clamp(0.01, 0.95);
        let press = interval
            .mul_f64(duty)
            .max(Duration::from_millis(1))
            .min(interval);

        let burst = if config.burst_enabled {
            config.burst_clicks.clamp(1, 10)
        } else {
            1
        };
        let burst_gap = Duration::from_secs_f64(config.burst_gap_ms.max(0.0) / 1000.0);

        let mut interrupted = false;

        for index in 0..burst {
            if !shared.active.load(Ordering::Acquire) || shared.shutdown.load(Ordering::Acquire) {
                interrupted = true;
                break;
            }

            if limit_reached(&config, shared) {
                shared.stop_due_to_limit();
                interrupted = true;
                break;
            }

            let mut guard = ButtonGuard::press(config.button);
            let held = sleep_interruptible(shared, press);
            guard.release();

            if !held {
                interrupted = true;
                break;
            }

            shared.clicks.fetch_add(1, Ordering::Relaxed);

            if index + 1 < burst && !sleep_interruptible(shared, burst_gap) {
                interrupted = true;
                break;
            }
        }

        if interrupted {
            break;
        }

        if limit_reached(&config, shared) {
            shared.stop_due_to_limit();
            break;
        }

        let elapsed = cycle_start.elapsed();
        if elapsed < interval && !sleep_interruptible(shared, interval - elapsed) {
            break;
        }
    }
}

fn run_turbo_session(shared: &Shared) {
    let mut config = shared.config_snapshot();
    let mut tick: u32 = 0;

    while shared.active.load(Ordering::Acquire) && !shared.shutdown.load(Ordering::Acquire) {
        if tick.is_multiple_of(16) {
            config = shared.config_snapshot();
            if !config.turbo_enabled {
                break;
            }
            if shared.paused_for_bind.load(Ordering::Acquire)
                || (config.disable_in_own_window && own_window_is_foreground())
            {
                if !sleep_interruptible(shared, Duration::from_millis(10)) {
                    break;
                }
                continue;
            }
        }
        tick = tick.wrapping_add(1);

        if limit_reached(&config, shared) {
            shared.stop_due_to_limit();
            break;
        }

        if config.turbo_uncapped {
            send_click_pair(config.button);
            shared.clicks.fetch_add(1, Ordering::Relaxed);
            // Brief sub-100us yield keeps the Windows input pump and cursor responsive.
            spin_sleep::sleep(Duration::from_micros(60));
            continue;
        }

        let cycle_start = Instant::now();
        let interval = Duration::from_secs_f64(1.0 / config.turbo_cps.clamp(100.0, 5000.0));

        if interval >= Duration::from_millis(4) {
            let mut guard = ButtonGuard::press(config.button);
            let hold = interval.mul_f64(0.25).min(Duration::from_millis(2));
            let held = sleep_interruptible(shared, hold);
            guard.release();
            if !held {
                break;
            }
        } else {
            send_click_pair(config.button);
        }

        shared.clicks.fetch_add(1, Ordering::Relaxed);

        let elapsed = cycle_start.elapsed();
        if elapsed < interval {
            let rem = interval - elapsed;
            if rem > Duration::from_millis(40) {
                if !sleep_interruptible(shared, rem) {
                    break;
                }
            } else {
                spin_sleep::sleep(rem);
            }
        }
    }
}

fn limit_reached(config: &Config, shared: &Shared) -> bool {
    config.click_limit > 0 && shared.clicks.load(Ordering::Relaxed) >= config.click_limit
}

fn sample_cps<R: Rng + ?Sized>(config: &Config, rng: &mut R) -> f64 {
    let base = config.cps.clamp(1.0, 100.0);

    if !config.jitter_enabled {
        return base;
    }

    let low = config
        .jitter_min_cps
        .min(config.jitter_max_cps)
        .clamp(1.0, 100.0);
    let high = config
        .jitter_max_cps
        .max(config.jitter_min_cps)
        .clamp(low, 100.0);
    let mean = base.clamp(low, high);
    let sigma = ((high - low) / 6.0).max(0.01);

    Normal::new(mean, sigma)
        .map(|normal| normal.sample(rng).clamp(low, high))
        .unwrap_or(base)
}

fn uniform<R: Rng + ?Sized>(rng: &mut R, first: f64, second: f64) -> f64 {
    let (low, high) = if first <= second {
        (first, second)
    } else {
        (second, first)
    };

    if high - low <= f64::EPSILON {
        low
    } else {
        rng.random_range(low..high)
    }
}

fn sleep_interruptible(shared: &Shared, duration: Duration) -> bool {
    // Long sleeps are split into reasonably sized chunks so a stop request is
    // noticed quickly. Each chunk itself uses spin_sleep for precision, but
    // only the final sub-millisecond part of a chunk is actually spun on.
    const MAX_CHUNK: Duration = Duration::from_millis(50);

    let started = Instant::now();

    while started.elapsed() < duration {
        if !shared.active.load(Ordering::Acquire) || shared.shutdown.load(Ordering::Acquire) {
            return false;
        }

        let remaining = duration.saturating_sub(started.elapsed());
        spin_sleep::sleep(remaining.min(MAX_CHUNK));
    }

    shared.active.load(Ordering::Acquire) && !shared.shutdown.load(Ordering::Acquire)
}

fn is_hotkey_down(vk: u16, mouse: &PhysicalMouseState) -> bool {
    if vk == 0 {
        return false;
    }

    // For mouse buttons, rely strictly on physical (non-injected) WH_MOUSE_LL
    // state so SendInput clicks never self-cancel Hold or trigger Toggle.
    if let Some(physical_down) = mouse.is_down(vk) {
        return physical_down;
    }

    unsafe { (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0 }
}

fn own_window_is_foreground() -> bool {
    unsafe {
        let window = GetForegroundWindow();
        if window.0.is_null() {
            return false;
        }

        let mut process_id = 0u32;
        GetWindowThreadProcessId(window, Some(&mut process_id as *mut u32));
        process_id == std::process::id()
    }
}

struct ButtonGuard {
    button: ClickButton,
    down: bool,
}

impl ButtonGuard {
    fn press(button: ClickButton) -> Self {
        send_button(button, true);
        Self { button, down: true }
    }

    fn release(&mut self) {
        if self.down {
            send_button(self.button, false);
            self.down = false;
        }
    }
}

impl Drop for ButtonGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn send_button(button: ClickButton, down: bool) {
    let input = make_mouse_input(button, down);
    let _ = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
}

fn send_click_pair(button: ClickButton) {
    let inputs = [
        make_mouse_input(button, true),
        make_mouse_input(button, false),
    ];
    let _ = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
}

fn make_mouse_input(button: ClickButton, down: bool) -> INPUT {
    let (flags, mouse_data) = match button {
        ClickButton::Left => (
            if down {
                MOUSEEVENTF_LEFTDOWN
            } else {
                MOUSEEVENTF_LEFTUP
            },
            0,
        ),
        ClickButton::Right => (
            if down {
                MOUSEEVENTF_RIGHTDOWN
            } else {
                MOUSEEVENTF_RIGHTUP
            },
            0,
        ),
        ClickButton::Middle => (
            if down {
                MOUSEEVENTF_MIDDLEDOWN
            } else {
                MOUSEEVENTF_MIDDLEUP
            },
            0,
        ),
        ClickButton::X1 => (
            if down {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            XBUTTON1 as u32,
        ),
        ClickButton::X2 => (
            if down {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            XBUTTON2 as u32,
        ),
    };

    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
