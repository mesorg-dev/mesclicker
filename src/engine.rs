//! High-performance clicking engine, hotkey monitor, and WinAPI input backend.
//!
//! - The click worker thread runs at elevated Windows thread priority
//!   (`THREAD_PRIORITY_HIGHEST`) and sleeps on a `Condvar` when idle (0% CPU).
//! - Active configuration is published via a lock-free `ArcSwap<EngineConfig>`
//!   plus an `AtomicU64` version counter, so the hot click loop performs zero
//!   `Mutex` locks and zero heap allocations.
//! - Windows multimedia timer resolution is raised to 1 ms (`timeBeginPeriod(1)`)
//!   only for the duration of an active clicking session via an RAII guard, and
//!   paired with a hybrid `thread::sleep` + `std::hint::spin_loop` waiter.

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use rand::distr::Distribution;
use rand::{Rng, RngExt};
use rand_distr::Normal;

use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, XBUTTON1, XBUTTON2,
};

use crate::config::{ClickButton, ClickMode, Config, RampCurve, MAX_CPS, MIN_CPS};
use crate::cps::PhysicalMouseState;

const INPUT_SIZE: i32 = size_of::<INPUT>() as i32;

/// Compact, allocation-free `Copy` snapshot consumed by the worker and hotkey threads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EngineConfig {
    pub cps: f64,
    pub uncapped: bool,
    pub jitter_enabled: bool,
    pub jitter_min_cps: f64,
    pub jitter_max_cps: f64,
    pub ramp_enabled: bool,
    pub ramp_start_cps: f64,
    pub ramp_duration_ms: f64,
    pub ramp_curve: RampCurve,
    pub duty_enabled: bool,
    pub duty_min: f64,
    pub duty_max: f64,
    pub button: ClickButton,
    pub mode: ClickMode,
    pub hotkey_vk: u16,
    pub burst_enabled: bool,
    pub burst_clicks: u32,
    pub burst_gap_ms: f64,
    pub spike_enabled: bool,
    pub spike_chance: f64,
    pub spike_min_ms: f64,
    pub spike_max_ms: f64,
    pub click_limit: u64,
    pub disable_in_own_window: bool,
}

impl EngineConfig {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            cps: cfg.cps.clamp(MIN_CPS, MAX_CPS),
            uncapped: cfg.turbo_uncapped,
            jitter_enabled: cfg.jitter_enabled,
            jitter_min_cps: cfg.jitter_min_cps.clamp(MIN_CPS, MAX_CPS),
            jitter_max_cps: cfg.jitter_max_cps.clamp(MIN_CPS, MAX_CPS),
            ramp_enabled: cfg.ramp_enabled,
            ramp_start_cps: cfg.ramp_start_cps.clamp(MIN_CPS, MAX_CPS),
            ramp_duration_ms: cfg.ramp_duration_ms.clamp(50.0, 60_000.0),
            ramp_curve: cfg.ramp_curve,
            duty_enabled: cfg.duty_enabled,
            duty_min: cfg.duty_min.clamp(0.01, 0.95),
            duty_max: cfg.duty_max.clamp(0.01, 0.95),
            button: cfg.button,
            mode: cfg.mode,
            hotkey_vk: cfg.hotkey.map_or(0, |hk| hk.0),
            burst_enabled: cfg.burst_enabled,
            burst_clicks: cfg.burst_clicks.clamp(1, 10),
            burst_gap_ms: cfg.burst_gap_ms.clamp(0.0, 500.0),
            spike_enabled: cfg.spike_enabled,
            spike_chance: cfg.spike_chance.clamp(0.0, 1.0),
            spike_min_ms: cfg.spike_min_ms.clamp(0.0, 5000.0),
            spike_max_ms: cfg.spike_max_ms.clamp(0.0, 5000.0),
            click_limit: cfg.click_limit,
            disable_in_own_window: cfg.disable_in_own_window,
        }
    }

    #[inline]
    fn is_hard_fast_path(&self) -> bool {
        !self.jitter_enabled && !self.ramp_enabled && !self.burst_enabled && !self.spike_enabled
    }
}

/// Owns the worker and hotkey threads.
pub struct Engine {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    hotkeys: Option<JoinHandle<()>>,
}

struct Shared {
    engine_cfg: ArcSwap<EngineConfig>,
    cfg_version: AtomicU64,
    mouse: Arc<PhysicalMouseState>,
    active: AtomicBool,
    paused_for_bind: AtomicBool,
    shutdown: AtomicBool,
    limit_reached: AtomicBool,
    clicks: AtomicU64,
    actual_cps_bits: AtomicU64,
    wait_lock: Mutex<()>,
    wait_cv: Condvar,
    wake_ui: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Engine {
    pub fn new(initial_config: &Config, mouse: Arc<PhysicalMouseState>) -> Self {
        let snapshot = Arc::new(EngineConfig::from_config(initial_config));
        let shared = Arc::new(Shared {
            engine_cfg: ArcSwap::new(snapshot),
            cfg_version: AtomicU64::new(1),
            mouse,
            active: AtomicBool::new(false),
            paused_for_bind: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            limit_reached: AtomicBool::new(false),
            clicks: AtomicU64::new(0),
            actual_cps_bits: AtomicU64::new(0.0f64.to_bits()),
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

    /// Publishes an updated configuration snapshot lock-free to the engine threads.
    pub fn update_config(&self, config: &Config) {
        let next = Arc::new(EngineConfig::from_config(config));
        self.shared.engine_cfg.store(next);
        self.shared.cfg_version.fetch_add(1, Ordering::Release);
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

    pub fn actual_cps(&self) -> f64 {
        f64::from_bits(self.shared.actual_cps_bits.load(Ordering::Relaxed))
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
    /// changes from a background thread so the UI/tray can refresh on demand.
    pub fn set_wake_callback(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut slot) = self.shared.wake_ui.lock() {
            *slot = Some(callback);
        }
    }

    /// Signals all engine threads to stop and joins them cleanly.
    pub fn shutdown(&mut self) {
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

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Shared {
    fn activate(&self) {
        self.clicks.store(0, Ordering::Relaxed);
        self.actual_cps_bits
            .store(0.0f64.to_bits(), Ordering::Relaxed);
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
        self.actual_cps_bits
            .store(0.0f64.to_bits(), Ordering::Relaxed);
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

struct TimePeriodGuard;

impl TimePeriodGuard {
    fn acquire() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for TimePeriodGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

fn worker_loop(shared: Arc<Shared>) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }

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
    let mut last_vk: u16 = 0;
    let mut was_paused = false;
    let mut cached_ver = 0u64;
    let mut config = **shared.engine_cfg.load();

    while !shared.shutdown.load(Ordering::Acquire) {
        if shared.paused_for_bind.load(Ordering::Acquire) {
            was_paused = true;
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        let ver = shared.cfg_version.load(Ordering::Acquire);
        if ver != cached_ver {
            config = **shared.engine_cfg.load();
            cached_ver = ver;
        }

        let vk = config.hotkey_vk;
        let down = vk != 0 && is_hotkey_down(vk, &shared.mouse);

        // Avoid a false rising edge when the user changes or finishes capturing a bind.
        if vk != last_vk || was_paused {
            was_down = down;
            last_vk = vk;
            was_paused = false;
        }

        if vk != 0 {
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
        let sleep_ms = if vk == 0 && !shared.active.load(Ordering::Acquire) {
            50
        } else {
            10
        };
        thread::sleep(Duration::from_millis(sleep_ms));
    }
}

fn run_click_session(shared: &Shared) {
    let _timer_guard = TimePeriodGuard::acquire();
    let mut rng = rand::rng();

    let mut cached_ver = shared.cfg_version.load(Ordering::Acquire);
    let mut cfg = **shared.engine_cfg.load();
    let mut prepared = PreparedInputs::new(cfg.button);

    let mut session_start = Instant::now();
    let mut next_deadline = Instant::now();
    let mut last_fg_check = Instant::now() - Duration::from_secs(1);
    let mut in_own_window = false;

    let mut rate_window_start = Instant::now();
    let mut rate_window_clicks = 0u64;
    let mut uncapped_tick = 0u32;

    while shared.active.load(Ordering::Acquire) && !shared.shutdown.load(Ordering::Acquire) {
        let ver = shared.cfg_version.load(Ordering::Acquire);
        if ver != cached_ver {
            let prev_button = cfg.button;
            cfg = **shared.engine_cfg.load();
            cached_ver = ver;
            if cfg.button != prev_button {
                prepared = PreparedInputs::new(cfg.button);
            }
        }

        if cfg.disable_in_own_window {
            if last_fg_check.elapsed() >= Duration::from_millis(25) {
                in_own_window = own_window_is_foreground();
                last_fg_check = Instant::now();
            }
        } else {
            in_own_window = false;
        }

        if shared.paused_for_bind.load(Ordering::Acquire) || in_own_window {
            shared
                .actual_cps_bits
                .store(0.0f64.to_bits(), Ordering::Relaxed);
            thread::sleep(Duration::from_millis(10));
            // Reset ramp & pacing anchors when resuming from UI pause.
            session_start = Instant::now();
            next_deadline = Instant::now();
            rate_window_start = Instant::now();
            rate_window_clicks = 0;
            last_fg_check = Instant::now() - Duration::from_secs(1);
            continue;
        }

        if limit_reached(&cfg, shared) {
            shared.stop_due_to_limit();
            break;
        }

        // Uncapped maximum speed path
        if cfg.uncapped {
            prepared.send_pair();
            record_click(shared, &mut rate_window_start, &mut rate_window_clicks);

            uncapped_tick = uncapped_tick.wrapping_add(1);
            if uncapped_tick & 15 == 0 {
                // Brief periodic yield keeps Windows input pump and cursor responsive.
                spin_sleep_micros(shared, 40);
            } else {
                std::hint::spin_loop();
            }
            continue;
        }

        // Fast "Hard CPS" path: zero RNG / humanization overhead when Jitter, Ramp, Burst, Spike are off.
        if cfg.is_hard_fast_path() {
            if !wait_until_hybrid(shared, next_deadline) {
                break;
            }

            let target_cps = cfg.cps.clamp(MIN_CPS, MAX_CPS);
            let interval = Duration::from_secs_f64(1.0 / target_cps);

            if !cfg.duty_enabled {
                prepared.send_pair();
            } else {
                let duty = if (cfg.duty_max - cfg.duty_min).abs() <= 1e-6 {
                    cfg.duty_min
                } else {
                    uniform(&mut rng, cfg.duty_min, cfg.duty_max)
                }
                .clamp(0.01, 0.95);
                let hold = interval.mul_f64(duty);

                let mut guard = FastButtonGuard::press(&prepared);
                let held = wait_until_hybrid(shared, Instant::now() + hold);
                guard.release();
                if !held {
                    break;
                }
            }

            record_click(shared, &mut rate_window_start, &mut rate_window_clicks);

            if limit_reached(&cfg, shared) {
                shared.stop_due_to_limit();
                break;
            }

            next_deadline += interval;
            let now = Instant::now();
            if now > next_deadline + Duration::from_millis(40) {
                next_deadline = now;
            }
            continue;
        }

        // Modified CPS path: supports independent Jitter, Smooth Ramp, Duty Cycle, Burst, and Spike pauses.
        if !wait_until_hybrid(shared, next_deadline) {
            break;
        }

        if cfg.spike_enabled && rng.random_bool(cfg.spike_chance.clamp(0.0, 1.0)) {
            let pause_ms = uniform(&mut rng, cfg.spike_min_ms, cfg.spike_max_ms).max(0.0);
            if pause_ms > 0.0
                && !wait_until_hybrid(shared, Instant::now() + Duration::from_secs_f64(pause_ms / 1000.0))
            {
                break;
            }
            next_deadline = Instant::now();
        }

        let base_cps = if cfg.ramp_enabled {
            compute_ramped_cps(&cfg, session_start.elapsed())
        } else {
            cfg.cps.clamp(MIN_CPS, MAX_CPS)
        };

        let effective_cps = if cfg.jitter_enabled {
            sample_jitter_cps(&cfg, base_cps, &mut rng)
        } else {
            base_cps
        };

        let interval = Duration::from_secs_f64(1.0 / effective_cps.clamp(MIN_CPS, MAX_CPS));
        let burst = if cfg.burst_enabled {
            cfg.burst_clicks.clamp(1, 10)
        } else {
            1
        };
        let burst_gap = Duration::from_secs_f64(cfg.burst_gap_ms.max(0.0) / 1000.0);

        let mut interrupted = false;

        for index in 0..burst {
            if !shared.active.load(Ordering::Acquire) || shared.shutdown.load(Ordering::Acquire) {
                interrupted = true;
                break;
            }

            if limit_reached(&cfg, shared) {
                shared.stop_due_to_limit();
                interrupted = true;
                break;
            }

            if cfg.duty_enabled {
                let duty = uniform(&mut rng, cfg.duty_min, cfg.duty_max).clamp(0.01, 0.95);
                let hold = interval.mul_f64(duty);
                let mut guard = FastButtonGuard::press(&prepared);
                let held = wait_until_hybrid(shared, Instant::now() + hold);
                guard.release();
                if !held {
                    interrupted = true;
                    break;
                }
            } else {
                prepared.send_pair();
            }

            record_click(shared, &mut rate_window_start, &mut rate_window_clicks);

            if index + 1 < burst
                && !burst_gap.is_zero()
                && !wait_until_hybrid(shared, Instant::now() + burst_gap)
            {
                interrupted = true;
                break;
            }
        }

        if interrupted {
            break;
        }

        if limit_reached(&cfg, shared) {
            shared.stop_due_to_limit();
            break;
        }

        next_deadline += interval;
        let now = Instant::now();
        if now > next_deadline + Duration::from_millis(40) {
            next_deadline = now;
        }
    }

    shared
        .actual_cps_bits
        .store(0.0f64.to_bits(), Ordering::Relaxed);
}

#[inline]
fn record_click(shared: &Shared, window_start: &mut Instant, window_clicks: &mut u64) {
    shared.clicks.fetch_add(1, Ordering::Relaxed);
    *window_clicks += 1;

    let elapsed = window_start.elapsed();
    if elapsed >= Duration::from_millis(200)
        || (*window_clicks >= 4 && elapsed >= Duration::from_millis(50))
    {
        let rate = (*window_clicks as f64) / elapsed.as_secs_f64();
        shared
            .actual_cps_bits
            .store(rate.to_bits(), Ordering::Relaxed);
        *window_start = Instant::now();
        *window_clicks = 0;
    }
}

#[inline]
fn limit_reached(cfg: &EngineConfig, shared: &Shared) -> bool {
    cfg.click_limit > 0 && shared.clicks.load(Ordering::Relaxed) >= cfg.click_limit
}

fn compute_ramped_cps(cfg: &EngineConfig, elapsed: Duration) -> f64 {
    let target = cfg.cps.clamp(MIN_CPS, MAX_CPS);
    let start = cfg.ramp_start_cps.clamp(MIN_CPS, MAX_CPS);
    let duration_secs = (cfg.ramp_duration_ms / 1000.0).max(0.05);
    let t = (elapsed.as_secs_f64() / duration_secs).clamp(0.0, 1.0);
    let factor = match cfg.ramp_curve {
        RampCurve::Linear => t,
        RampCurve::EaseOut => 1.0 - (1.0 - t) * (1.0 - t),
    };
    (start + (target - start) * factor).clamp(MIN_CPS, MAX_CPS)
}

fn sample_jitter_cps<R: Rng + ?Sized>(cfg: &EngineConfig, base_cps: f64, rng: &mut R) -> f64 {
    let min_c = cfg
        .jitter_min_cps
        .min(cfg.jitter_max_cps)
        .clamp(MIN_CPS, MAX_CPS);
    let max_c = cfg
        .jitter_max_cps
        .max(cfg.jitter_min_cps)
        .clamp(min_c, MAX_CPS);

    let (low, high, mean) = if cfg.ramp_enabled {
        let target = cfg.cps.clamp(MIN_CPS, MAX_CPS);
        let ratio = base_cps / target;
        let l = (min_c * ratio).clamp(MIN_CPS, MAX_CPS);
        let h = (max_c * ratio).clamp(l, MAX_CPS);
        (l, h, base_cps.clamp(l, h))
    } else {
        (min_c, max_c, base_cps.clamp(min_c, max_c))
    };

    if (high - low) <= 0.01 {
        return mean;
    }

    let sigma = ((high - low) / 6.0).max(0.01);
    Normal::new(mean, sigma)
        .map(|normal| normal.sample(rng).clamp(low, high))
        .unwrap_or(mean)
}

#[inline]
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

/// Hybrid waiter: uses `thread::sleep` in <=25 ms chunks until within ~2 ms of
/// `deadline` (backed by `timeBeginPeriod(1)`), then finishes with `spin_loop()`.
fn wait_until_hybrid(shared: &Shared, deadline: Instant) -> bool {
    loop {
        if !shared.active.load(Ordering::Acquire) || shared.shutdown.load(Ordering::Acquire) {
            return false;
        }

        let now = Instant::now();
        if now >= deadline {
            return true;
        }

        let remaining = deadline.duration_since(now);
        if remaining > Duration::from_millis(2) {
            let coarse = (remaining - Duration::from_millis(2)).min(Duration::from_millis(25));
            thread::sleep(coarse);
        } else {
            let mut spins = 0u32;
            while Instant::now() < deadline {
                if (spins & 63) == 0
                    && (!shared.active.load(Ordering::Acquire)
                        || shared.shutdown.load(Ordering::Acquire))
                {
                    return false;
                }
                std::hint::spin_loop();
                spins = spins.wrapping_add(1);
            }
            return shared.active.load(Ordering::Acquire)
                && !shared.shutdown.load(Ordering::Acquire);
        }
    }
}

#[inline]
fn spin_sleep_micros(shared: &Shared, micros: u64) {
    let deadline = Instant::now() + Duration::from_micros(micros);
    let mut spins = 0u32;
    while Instant::now() < deadline {
        if (spins & 63) == 0
            && (!shared.active.load(Ordering::Acquire) || shared.shutdown.load(Ordering::Acquire))
        {
            break;
        }
        std::hint::spin_loop();
        spins = spins.wrapping_add(1);
    }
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

#[derive(Clone, Copy)]
struct PreparedInputs {
    down: [INPUT; 1],
    up: [INPUT; 1],
    pair: [INPUT; 2],
}

impl PreparedInputs {
    fn new(button: ClickButton) -> Self {
        let down_in = make_mouse_input(button, true);
        let up_in = make_mouse_input(button, false);
        Self {
            down: [down_in],
            up: [up_in],
            pair: [down_in, up_in],
        }
    }

    #[inline]
    fn send_down(&self) {
        let _ = unsafe { SendInput(&self.down, INPUT_SIZE) };
    }

    #[inline]
    fn send_up(&self) {
        let _ = unsafe { SendInput(&self.up, INPUT_SIZE) };
    }

    #[inline]
    fn send_pair(&self) {
        let _ = unsafe { SendInput(&self.pair, INPUT_SIZE) };
    }
}

struct FastButtonGuard<'a> {
    inputs: &'a PreparedInputs,
    down: bool,
}

impl<'a> FastButtonGuard<'a> {
    #[inline]
    fn press(inputs: &'a PreparedInputs) -> Self {
        inputs.send_down();
        Self { inputs, down: true }
    }

    #[inline]
    fn release(&mut self) {
        if self.down {
            self.inputs.send_up();
            self.down = false;
        }
    }
}

impl Drop for FastButtonGuard<'_> {
    fn drop(&mut self) {
        self.release();
    }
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
