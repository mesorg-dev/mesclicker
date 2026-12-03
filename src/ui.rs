//! Dark minimalist Linear / Nothing OS inspired UI on `eframe` / `egui`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, ColorImage, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect,
    Response, RichText, ScreenshotCallback, Sense, Stroke, StrokeKind, Ui, Vec2, ViewportCommand,
};
use image::GenericImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

use crate::background::BackgroundManager;
use crate::config::{
    ClickButton, ClickMode, Config, Hotkey, Language, OverlayDisplay, RampCurve, MAX_CPS, MIN_CPS,
};
use crate::cps::{CpsCounter, CpsReading, PhysicalMouseState};
use crate::engine::Engine;
use crate::i18n::{self, Strings};
use crate::overlay::OverlayState;
use crate::tray::{TrayAction, TrayManager, TraySnapshot};

const BG_BASE: Color32 = Color32::from_rgb(12, 13, 16);
const SURFACE_CTRL: Color32 = Color32::from_rgb(23, 25, 31);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(240, 241, 245);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(152, 157, 168);
const TEXT_MUTED: Color32 = Color32::from_rgb(104, 109, 120);
const BORDER_SUBTLE: Color32 = Color32::from_rgba_premultiplied(20, 20, 20, 20);
const BORDER_HOVER: Color32 = Color32::from_rgba_premultiplied(42, 42, 42, 42);
const ACTIVE_GREEN: Color32 = Color32::from_rgb(112, 204, 152);
const WARN_AMBER: Color32 = Color32::from_rgb(205, 165, 110);

const SLIDER_MAX_CPS: f64 = 1000.0;
const STATS_REFRESH_INTERVAL: Duration = Duration::from_millis(36); // ~28 Hz

const ACCENT_SWATCHES: [(&str, [u8; 3]); 5] = [
    ("Slate", [130, 175, 218]),
    ("Bone", [216, 218, 224]),
    ("Sage", [126, 178, 152]),
    ("Amber", [205, 165, 110]),
    ("Rose", [196, 112, 118]),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Clicker,
    Overlay,
    Appearance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopbarAction {
    None,
    Minimize,
    CloseOrTray,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilePickerTarget {
    MainBg,
    OverlayBg,
}

const SCREENSHOT_STEPS: [(Tab, &str); 3] = [
    (Tab::Clicker, "preview-clicker.png"),
    (Tab::Overlay, "preview-overlay.png"),
    (Tab::Appearance, "preview-appearance.png"),
];

struct ScreenshotRunner {
    output_dir: PathBuf,
    step: usize,
    settle_frames: u8,
    pending_rx: Option<Receiver<Arc<ColorImage>>>,
    captured: Vec<image::RgbaImage>,
    failed_flag: Arc<AtomicBool>,
}

impl ScreenshotRunner {
    fn new(output_dir: PathBuf, failed_flag: Arc<AtomicBool>) -> Self {
        Self {
            output_dir,
            step: 0,
            settle_frames: 0,
            pending_rx: None,
            captured: Vec::with_capacity(SCREENSHOT_STEPS.len()),
            failed_flag,
        }
    }

    fn current_tab(&self) -> Tab {
        SCREENSHOT_STEPS
            .get(self.step)
            .map_or(Tab::Clicker, |(tab, _)| *tab)
    }

    fn tick(&mut self, ctx: &egui::Context) -> bool {
        if self.step >= SCREENSHOT_STEPS.len() {
            return true;
        }

        if let Some(rx) = &self.pending_rx {
            let Ok(color_img) = rx.try_recv() else {
                ctx.request_repaint_after(Duration::from_millis(16));
                return false;
            };
            self.pending_rx = None;

            let (_, file_name) = SCREENSHOT_STEPS[self.step];
            match save_color_image_png(&color_img, &self.output_dir.join(file_name)) {
                Ok(rgba) => self.captured.push(rgba),
                Err(err) => {
                    eprintln!("MesClicker screenshot error ({file_name}): {err}");
                    self.failed_flag.store(true, Ordering::Release);
                    return true;
                }
            }

            self.step += 1;
            self.settle_frames = 0;

            if self.step >= SCREENSHOT_STEPS.len() {
                if let Err(err) = save_collage(&self.captured, &self.output_dir.join("preview.png"))
                {
                    eprintln!("MesClicker collage error: {err}");
                    self.failed_flag.store(true, Ordering::Release);
                }
                return true;
            }

            ctx.request_repaint();
            return false;
        }

        if self.settle_frames < 5 {
            self.settle_frames += 1;
            ctx.request_repaint();
            return false;
        }

        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);
        let repaint_ctx = ctx.clone();
        ctx.send_viewport_cmd(ViewportCommand::Screenshot(ScreenshotCallback::new(
            move |image| {
                let _ = tx.send(image);
                repaint_ctx.request_repaint();
            },
        )));
        ctx.request_repaint();
        false
    }
}

pub struct MesClickerApp {
    config: Arc<Mutex<Config>>,
    engine: Engine,
    cps: CpsCounter,
    overlay: OverlayState,
    background: BackgroundManager,
    tray: Option<TrayManager>,
    main_hwnd: isize,
    hidden_to_tray: bool,
    force_exit: bool,
    shut_down: bool,
    tab: Tab,
    listening_for_bind: bool,
    bind_wait_lmb_release: bool,
    capture_started_at: Instant,
    profile_name_input: String,
    file_picker_rx: Option<(FilePickerTarget, Receiver<Option<PathBuf>>)>,
    dirty_since: Option<Instant>,
    theme_applied: bool,
    wake_installed: bool,
    last_stats_sample: Instant,
    cached_clicks: u64,
    cached_engine_cps: f64,
    cached_reading: CpsReading,
    screenshot: Option<ScreenshotRunner>,
}

impl MesClickerApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: Arc<Mutex<Config>>,
        engine: Engine,
        cps: CpsCounter,
        screenshot_dir: Option<PathBuf>,
        screenshot_failed: Arc<AtomicBool>,
    ) -> Self {
        let main_hwnd = cc
            .window_handle()
            .ok()
            .and_then(|handle| match handle.as_raw() {
                RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);

        let (overlay_state, active_profile, start_hidden) = {
            let cfg = config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut ov = OverlayState::default();
            ov.sync_from_config(&cfg.overlay, &cc.egui_ctx);
            (
                ov,
                cfg.active_profile.clone().unwrap_or_default(),
                cfg.start_minimized_to_tray && screenshot_dir.is_none(),
            )
        };

        let screenshot = screenshot_dir.map(|dir| ScreenshotRunner::new(dir, screenshot_failed));

        Self {
            config,
            engine,
            cps,
            overlay: overlay_state,
            background: BackgroundManager::default(),
            tray: None,
            main_hwnd,
            hidden_to_tray: start_hidden,
            force_exit: false,
            shut_down: false,
            tab: Tab::Clicker,
            listening_for_bind: false,
            bind_wait_lmb_release: false,
            capture_started_at: Instant::now(),
            profile_name_input: active_profile,
            file_picker_rx: None,
            dirty_since: None,
            theme_applied: false,
            wake_installed: false,
            last_stats_sample: Instant::now() - STATS_REFRESH_INTERVAL,
            cached_clicks: 0,
            cached_engine_cps: 0.0,
            cached_reading: CpsReading::default(),
            screenshot,
        }
    }

    fn install_runtime_hooks(&mut self, ctx: &egui::Context) {
        if !self.theme_applied {
            apply_base_style(ctx);
            self.theme_applied = true;
        }

        if !self.wake_installed {
            let repaint_ctx = ctx.clone();
            self.engine
                .set_wake_callback(Arc::new(move || repaint_ctx.request_repaint()));

            let cfg_snap = self
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();

            self.cps.set_blocked_side_vk(cfg_snap.blocked_side_vk());

            if self.screenshot.is_none() {
                let tray_snap = TraySnapshot::from_state(
                    &cfg_snap,
                    self.engine.is_active(),
                    !self.hidden_to_tray,
                );
                self.tray = TrayManager::start(tray_snap, ctx.clone(), self.main_hwnd);
            }

            self.wake_installed = true;
        }

        if !self.hidden_to_tray {
            let configured_bg = self
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .background_path
                .clone();
            self.background
                .sync_initial(configured_bg.as_deref(), ctx);
        }
    }

    fn process_tray_actions(&mut self, ctx: &egui::Context) {
        let mut actions = Vec::new();
        if let Some(tray) = &self.tray {
            while let Some(action) = tray.try_recv_action() {
                actions.push(action);
            }
        }

        if actions.is_empty() {
            return;
        }

        let mut cfg_changed = false;
        let mut cfg = self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        for action in actions {
            match action {
                TrayAction::ShowWindow => {
                    self.show_from_tray(ctx);
                }
                TrayAction::ToggleShowHide => {
                    if self.hidden_to_tray {
                        self.show_from_tray(ctx);
                    } else {
                        self.hide_to_tray(ctx);
                    }
                }
                TrayAction::ToggleClicking => {
                    self.engine.toggle();
                }
                TrayAction::ToggleJitter => {
                    cfg.jitter_enabled = !cfg.jitter_enabled;
                    cfg_changed = true;
                }
                TrayAction::ToggleRamp => {
                    cfg.ramp_enabled = !cfg.ramp_enabled;
                    cfg_changed = true;
                }
                TrayAction::ToggleHardMode => {
                    if cfg.is_hard_mode() {
                        cfg.jitter_enabled = true;
                    } else {
                        cfg.enable_hard_mode();
                    }
                    cfg_changed = true;
                }
                TrayAction::Exit => {
                    self.force_exit = true;
                    self.shutdown_all();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }

        if cfg_changed {
            cfg.sanitize();
            self.engine.update_config(&cfg);
            if let Ok(mut guard) = self.config.lock() {
                *guard = cfg;
            }
            self.dirty_since = Some(Instant::now());
        }
    }

    fn sync_tray_state(&mut self) {
        if let Some(tray) = &mut self.tray {
            let active = self.engine.is_active();
            let snap = {
                let cfg = self
                    .config
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                TraySnapshot::from_state(&cfg, active, !self.hidden_to_tray)
            };
            tray.sync(snap);
        }
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.save_now();
        self.hidden_to_tray = true;
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        self.sync_tray_state();
    }

    fn show_from_tray(&mut self, ctx: &egui::Context) {
        self.hidden_to_tray = false;
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.sync_tray_state();
    }

    fn shutdown_all(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.engine.set_active(false);
        self.engine.set_listening_for_bind(false);
        self.overlay.destroy();
        self.save_now();
        self.engine.shutdown();
        self.cps.shutdown();
        if let Some(mut tray) = self.tray.take() {
            tray.shutdown();
        }
    }

    fn sample_stats(&mut self, force: bool, is_screenshot: bool) {
        if is_screenshot {
            self.cached_clicks = 0;
            self.cached_engine_cps = 14.0;
            self.cached_reading = CpsReading {
                left: 14.0,
                right: 0.0,
            };
            return;
        }

        if force || self.last_stats_sample.elapsed() >= STATS_REFRESH_INTERVAL {
            self.cached_clicks = self.engine.clicks_done();
            self.cached_engine_cps = self.engine.actual_cps();
            self.cached_reading = self.cps.current();
            self.last_stats_sample = Instant::now();
        }
    }

    fn poll_file_picker(&mut self, ctx: &egui::Context) -> bool {
        let Some((target, rx)) = &self.file_picker_rx else {
            return false;
        };
        let target = *target;
        let Ok(picked) = rx.try_recv() else {
            return false;
        };

        self.file_picker_rx = None;
        if let Some(path) = picked {
            let mut cfg = self
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match target {
                FilePickerTarget::MainBg => {
                    self.background.load(path.clone(), ctx);
                    cfg.background_path = Some(path);
                }
                FilePickerTarget::OverlayBg => {
                    self.overlay.load_background(path.clone(), ctx);
                    cfg.overlay.background_path = Some(path);
                }
            }
            return true;
        }
        false
    }

    fn open_background_picker(&mut self, target: FilePickerTarget, ctx: &egui::Context) {
        if self.file_picker_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.file_picker_rx = Some((target, rx));
        let repaint_ctx = ctx.clone();

        thread::Builder::new()
            .name("mesclicker-file-dialog".to_owned())
            .spawn(move || {
                let picked = rfd::FileDialog::new()
                    .set_title("Select Background Image or GIF")
                    .add_filter(
                        "Images & GIF",
                        &["png", "jpg", "jpeg", "webp", "gif", "bmp"],
                    )
                    .pick_file();
                let _ = tx.send(picked);
                repaint_ctx.request_repaint();
            })
            .ok();
    }

    fn flush_debounced_save(&mut self) {
        let Some(since) = self.dirty_since else {
            return;
        };
        if since.elapsed() < Duration::from_millis(350) {
            return;
        }
        self.save_now();
    }

    fn save_now(&mut self) {
        self.dirty_since = None;
        if self.screenshot.is_some() {
            return;
        }
        if let Ok(mut cfg) = self.config.lock() {
            cfg.sanitize();
            if let Err(err) = cfg.save() {
                eprintln!("MesClicker: could not save config: {err}");
            }
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) -> bool {
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if !close_requested {
            return false;
        }

        let minimize_on_close = self
            .config
            .lock()
            .map(|c| c.minimize_to_tray_on_close)
            .unwrap_or(false);

        if !self.force_exit && minimize_on_close && self.tray.is_some() && self.screenshot.is_none()
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.hide_to_tray(ctx);
            false
        } else {
            self.shutdown_all();
            true
        }
    }
}

impl eframe::App for MesClickerApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Keep secondary transparent overlay viewports clear to alpha 0 while
        // the root viewport paints its opaque BG_BASE background.
        [0.0, 0.0, 0.0, 0.0]
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.install_runtime_hooks(ctx);
        self.process_tray_actions(ctx);
        self.sync_tray_state();
        self.flush_debounced_save();
        if self.handle_close_request(ctx) {
            return;
        }

        if self.hidden_to_tray && self.screenshot.is_none() && !self.shut_down {
            let mut cfg = self
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let accent =
                Color32::from_rgb(cfg.accent_color[0], cfg.accent_color[1], cfg.accent_color[2]);
            let active = self.engine.is_active();
            self.sample_stats(false, false);
            let overlay_update = self.overlay.show(
                ctx,
                &mut cfg.overlay,
                accent,
                active,
                self.cached_reading,
                false,
            );
            if overlay_update.changed {
                cfg.sanitize();
                if let Ok(mut guard) = self.config.lock() {
                    *guard = cfg;
                }
                self.dirty_since = Some(Instant::now());
            }
            if let Some(delay) = overlay_update.next_repaint {
                ctx.request_repaint_after(delay);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.install_runtime_hooks(&ctx);
        self.process_tray_actions(&ctx);

        let is_screenshot = self.screenshot.is_some();
        let closing = self.handle_close_request(&ctx);
        if closing {
            return;
        }

        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if minimized && self.dirty_since.is_some() {
            self.save_now();
        }

        let mut changed = self.poll_file_picker(&ctx);

        if self.listening_for_bind {
            let mouse = self.cps.mouse_state();
            if let Some(capture) = poll_hotkey_capture(
                &mut self.bind_wait_lmb_release,
                self.capture_started_at,
                &mouse,
            ) {
                self.listening_for_bind = false;
                self.engine.set_listening_for_bind(false);

                let mut cfg_guard = self
                    .config
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match capture {
                    BindCapture::Cancelled => {}
                    BindCapture::Cleared => {
                        cfg_guard.hotkey = None;
                        changed = true;
                    }
                    BindCapture::Bound(hk) => {
                        cfg_guard.hotkey = Some(hk);
                        changed = true;
                    }
                }
                self.cps.set_blocked_side_vk(cfg_guard.blocked_side_vk());
                self.engine.update_config(&cfg_guard);
            }
        }

        let mut cfg = self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        let accent =
            Color32::from_rgb(cfg.accent_color[0], cfg.accent_color[1], cfg.accent_color[2]);
        ctx.global_style_mut(|style| {
            style.visuals.selection.bg_fill = accent.gamma_multiply(0.35);
            style.visuals.selection.stroke = Stroke::new(1.0, accent);
        });

        let panel_alpha = (cfg.panel_opacity.clamp(0.45, 1.0) * 255.0).round() as u8;
        let card_bg = Color32::from_rgba_unmultiplied(20, 21, 26, panel_alpha);
        let topbar_bg = Color32::from_rgb(15, 16, 20);
        let dimming = cfg.background_dimming;

        if let Some(runner) = &self.screenshot {
            self.tab = runner.current_tab();
        }

        let active = self.engine.is_active();
        let limit_reached = self.engine.click_limit_reached();
        self.sample_stats(false, is_screenshot);
        let clicks = self.cached_clicks;
        let engine_cps = self.cached_engine_cps;
        let reading = self.cached_reading;

        let mut topbar_action = TopbarAction::None;
        let t = i18n::tr(cfg.language);

        if !self.hidden_to_tray {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(BG_BASE))
                .show(ui, |ui| {
                    let outer_rect = ui.max_rect();
                    if !minimized {
                        self.background
                            .update_and_paint(&ctx, ui.painter(), outer_rect, dimming);
                    }

                    ui.painter().rect_stroke(
                        outer_rect.shrink(0.5),
                        0.0,
                        Stroke::new(1.0, BORDER_SUBTLE),
                        StrokeKind::Inside,
                    );

                    topbar_action = draw_topbar(ui, &ctx, topbar_bg, accent, active);

                    ui.add_space(8.0);
                    changed |= draw_tab_bar(ui, &mut self.tab, &mut cfg.language, t, accent);
                    ui.add_space(8.0);

                    let content_rect = ui.available_rect_before_wrap().shrink2(Vec2::new(14.0, 0.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(content_rect), |ui| {
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(content_rect.width());
                                match self.tab {
                                    Tab::Clicker => {
                                        changed |= self.draw_clicker_tab(
                                            ui,
                                            &mut cfg,
                                            t,
                                            card_bg,
                                            accent,
                                            active,
                                            limit_reached,
                                            clicks,
                                            engine_cps,
                                            reading,
                                        );
                                    }
                                    Tab::Overlay => {
                                        changed |= self.draw_overlay_tab(
                                            ui,
                                            &ctx,
                                            &mut cfg,
                                            t,
                                            card_bg,
                                            accent,
                                            reading.left,
                                            reading.right,
                                        );
                                    }
                                    Tab::Appearance => {
                                        changed |= self.draw_appearance_tab(
                                            ui, &ctx, &mut cfg, t, card_bg, accent,
                                        );
                                    }
                                }
                                ui.add_space(12.0);
                            });
                    });
                });
        }

        let overlay_update = if is_screenshot {
            crate::overlay::OverlayUpdate {
                changed: false,
                next_repaint: None,
            }
        } else {
            self.overlay.show(
                &ctx,
                &mut cfg.overlay,
                accent,
                active,
                reading,
                false,
            )
        };
        changed |= overlay_update.changed;

        if changed {
            cfg.sanitize();
            self.overlay.sync_from_config(&cfg.overlay, &ctx);
            if !self.listening_for_bind {
                self.cps.set_blocked_side_vk(cfg.blocked_side_vk());
            }
            self.engine.update_config(&cfg);
            if let Ok(mut guard) = self.config.lock() {
                *guard = cfg;
            }
            self.dirty_since = Some(Instant::now());
        }

        match topbar_action {
            TopbarAction::None => {}
            TopbarAction::Minimize => {
                self.save_now();
                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
            }
            TopbarAction::CloseOrTray => {
                let minimize_on_close = self
                    .config
                    .lock()
                    .map(|c| c.minimize_to_tray_on_close)
                    .unwrap_or(false);
                if minimize_on_close && self.tray.is_some() && !is_screenshot {
                    self.hide_to_tray(&ctx);
                } else {
                    self.force_exit = true;
                    self.shutdown_all();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    return;
                }
            }
        }

        self.sync_tray_state();
        self.flush_debounced_save();

        // Throttle UI stats redraw to ~25 Hz (40 ms) while active and visible,
        // 16 ms only during hotkey capture or file dialog, and 0 Hz when idle or hidden.
        let mut desired_repaint: Option<Duration> = overlay_update.next_repaint;
        let urgent = if self.listening_for_bind || self.file_picker_rx.is_some() {
            Some(Duration::from_millis(16))
        } else if active && !minimized && !self.hidden_to_tray {
            Some(Duration::from_millis(40))
        } else if self.dirty_since.is_some() {
            Some(Duration::from_millis(360))
        } else {
            None
        };
        if let Some(u) = urgent {
            desired_repaint = Some(match desired_repaint {
                Some(d) => d.min(u),
                None => u,
            });
        }
        if let Some(delay) = desired_repaint {
            ctx.request_repaint_after(delay);
        }

        if let Some(runner) = &mut self.screenshot {
            if runner.tick(&ctx) {
                self.force_exit = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }
}

impl MesClickerApp {
    #[allow(clippy::too_many_arguments)]
    fn draw_clicker_tab(
        &mut self,
        ui: &mut Ui,
        cfg: &mut Config,
        t: &Strings,
        card_bg: Color32,
        accent: Color32,
        active: bool,
        limit_reached: bool,
        clicks: u64,
        engine_cps: f64,
        reading: CpsReading,
    ) -> bool {
        let mut changed = false;

        // 1. Status & Launch
        section_card(ui, card_bg, t.section_status, |ui| {
            ui.horizontal(|ui| {
                let status_color = if active {
                    ACTIVE_GREEN
                } else if limit_reached {
                    WARN_AMBER
                } else {
                    TEXT_MUTED
                };
                let status_text = if active {
                    t.status_active
                } else if limit_reached {
                    t.status_limit
                } else {
                    t.status_idle
                };

                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                ui.painter()
                    .circle_filled(dot_rect.center(), 4.0, status_color);

                ui.label(
                    RichText::new(status_text)
                        .size(15.5)
                        .strong()
                        .color(if active { ACTIVE_GREEN } else { TEXT_PRIMARY }),
                );

                ui.add_space(6.0);
                let cps_info = if active && engine_cps > 0.0 {
                    format!(
                        "{}: {:.1} | {} {:.0} / {} {:.0}",
                        t.engine_cps_prefix,
                        engine_cps,
                        t.btn_lmb,
                        reading.left,
                        t.btn_rmb,
                        reading.right
                    )
                } else {
                    format!(
                        "{} {:.1} | {} {:.1} ({:.1})",
                        t.btn_lmb,
                        reading.left,
                        t.btn_rmb,
                        reading.right,
                        reading.total()
                    )
                };
                ui.label(RichText::new(cps_info).size(11.0).color(TEXT_SECONDARY));

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let toggle_label = if active { t.btn_stop } else { t.btn_start };
                    let btn = egui::Button::new(
                        RichText::new(toggle_label)
                            .size(12.0)
                            .strong()
                            .color(if active { BG_BASE } else { TEXT_PRIMARY }),
                    )
                    .fill(if active { accent } else { SURFACE_CTRL })
                    .stroke(Stroke::new(
                        1.0,
                        if active { accent } else { BORDER_SUBTLE },
                    ))
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(62.0, 24.0));

                    if ui.add(btn).clicked() {
                        self.engine.toggle();
                    }

                    let hotkey_text = if self.listening_for_bind {
                        t.bind_listening.to_owned()
                    } else {
                        let key_label = if cfg.hotkey.is_none() {
                            t.bind_none.to_owned()
                        } else {
                            cfg.hotkey_label()
                        };
                        format!("{}: {key_label}", t.bind_prefix)
                    };
                    let hk_btn = egui::Button::new(RichText::new(hotkey_text).size(11.5).color(
                        if self.listening_for_bind {
                            accent
                        } else {
                            TEXT_PRIMARY
                        },
                    ))
                    .fill(SURFACE_CTRL)
                    .stroke(Stroke::new(
                        1.0,
                        if self.listening_for_bind {
                            accent
                        } else {
                            BORDER_SUBTLE
                        },
                    ))
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(88.0, 24.0));

                    if ui.add(hk_btn).clicked() {
                        self.listening_for_bind = !self.listening_for_bind;
                        self.bind_wait_lmb_release = self.listening_for_bind;
                        self.capture_started_at = Instant::now();
                        self.engine.set_listening_for_bind(self.listening_for_bind);
                        if self.listening_for_bind {
                            self.cps.set_blocked_side_vk(None);
                        } else {
                            self.cps.set_blocked_side_vk(cfg.blocked_side_vk());
                        }
                    }
                });
            });

            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{}: {clicks}", t.clicks_prefix))
                        .size(11.0)
                        .color(TEXT_MUTED),
                );
                if cfg.click_limit > 0 {
                    ui.label(
                        RichText::new(format!("/ {}", cfg.click_limit))
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                }
                if self.listening_for_bind {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(t.bind_hint)
                                .size(10.5)
                                .color(TEXT_SECONDARY),
                        );
                    });
                }
            });

            if cfg.button == ClickButton::Left
                && cfg.mode == ClickMode::Toggle
                && cfg.hotkey == Some(Hotkey(0x01))
            {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(t.lmb_toggle_warning)
                        .size(10.5)
                        .color(WARN_AMBER),
                );
            }
        });

        ui.add_space(7.0);

        // 2. Button & Trigger Mode
        section_card(ui, card_bg, t.section_input, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.button_label).size(12.0).color(TEXT_SECONDARY));
                changed |= segmented_choice(
                    ui,
                    &mut cfg.button,
                    &[
                        (ClickButton::Left, t.btn_lmb),
                        (ClickButton::Right, t.btn_rmb),
                        (ClickButton::Middle, t.btn_mmb),
                    ],
                    accent,
                );

                ui.add_space(8.0);
                ui.label(RichText::new(t.mode_label).size(12.0).color(TEXT_SECONDARY));
                changed |= segmented_choice(
                    ui,
                    &mut cfg.mode,
                    &[
                        (ClickMode::Toggle, t.mode_toggle),
                        (ClickMode::Hold, t.mode_hold),
                    ],
                    accent,
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    changed |= toggle_pill(ui, &mut cfg.disable_in_own_window, t.safe_ui, accent)
                        .on_hover_text(t.safe_ui_hover)
                        .changed();
                });
            });

            ui.add_space(5.0);
            ui.horizontal(|ui| {
                changed |= toggle_pill(
                    ui,
                    &mut cfg.block_hotkey_in_apps,
                    t.block_hotkey,
                    accent,
                )
                .on_hover_text(t.block_hotkey_hover)
                .changed();

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut cfg.click_limit)
                                .range(0..=1_000_000)
                                .speed(5.0),
                        )
                        .on_hover_text(t.limit_hover)
                        .changed();
                    ui.label(RichText::new(t.limit_label).size(11.5).color(TEXT_SECONDARY))
                        .on_hover_text(t.limit_hover);
                });
            });
        });

        ui.add_space(7.0);

        // 3. Speed & Modifiers
        section_card(ui, card_bg, t.section_speed, |ui| {
            let hard_mode = cfg.is_hard_mode();

            ui.horizontal(|ui| {
                ui.label(RichText::new(t.target_cps).size(12.0).color(TEXT_PRIMARY))
                    .on_hover_text(t.target_cps_hover);

                ui.add_space(4.0);
                changed |= toggle_pill(
                    ui,
                    &mut cfg.turbo_uncapped,
                    t.turbo_uncapped,
                    accent,
                )
                .on_hover_text(t.turbo_uncapped_hover)
                .changed();

                if !cfg.turbo_uncapped {
                    let hard_btn = egui::Button::new(RichText::new(t.hard_mode_badge).size(11.0).color(
                        if hard_mode {
                            ACTIVE_GREEN
                        } else {
                            TEXT_MUTED
                        },
                    ))
                    .fill(if hard_mode {
                        ACTIVE_GREEN.gamma_multiply(0.14)
                    } else {
                        SURFACE_CTRL
                    })
                    .stroke(Stroke::new(
                        1.0,
                        if hard_mode {
                            ACTIVE_GREEN.gamma_multiply(0.75)
                        } else {
                            BORDER_SUBTLE
                        },
                    ))
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(56.0, 22.0));

                    if ui.add(hard_btn).on_hover_text(t.hard_mode_hover).clicked() && !hard_mode {
                        cfg.enable_hard_mode();
                        changed = true;
                    }
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if cfg.turbo_uncapped {
                        ui.label(RichText::new("MAX").size(12.0).strong().color(accent));
                    } else {
                        let speed = if cfg.cps >= 100.0 { 5.0 } else { 0.5 };
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.cps)
                                    .range(MIN_CPS..=MAX_CPS)
                                    .speed(speed)
                                    .max_decimals(1)
                                    .suffix(t.cps_suffix),
                            )
                            .on_hover_text(t.target_cps_hover)
                            .changed();
                    }
                });
            });

            ui.add_enabled_ui(!cfg.turbo_uncapped, |ui| {
                let mut slider_cps = cfg.cps.clamp(MIN_CPS, SLIDER_MAX_CPS);
                let slider_resp = ui
                    .add(
                        egui::Slider::new(&mut slider_cps, MIN_CPS..=SLIDER_MAX_CPS)
                            .logarithmic(true)
                            .show_value(false),
                    )
                    .on_hover_text(t.target_cps_hover);
                if slider_resp.changed() {
                    cfg.cps = if slider_cps >= 50.0 {
                        slider_cps.round()
                    } else {
                        (slider_cps * 2.0).round() / 2.0
                    };
                    changed = true;
                }
            });

            ui.add_space(4.0);

            // Modifiers (disabled when Max Uncapped is active; sub-fields hidden when off)
            ui.add_enabled_ui(!cfg.turbo_uncapped, |ui| {
                // Jitter CPS
                ui.horizontal(|ui| {
                    changed |= toggle_pill(ui, &mut cfg.jitter_enabled, t.jitter, accent)
                        .on_hover_text(t.jitter_hover)
                        .changed();
                    if cfg.jitter_enabled {
                        ui.label(RichText::new(t.min_label).size(11.5).color(TEXT_SECONDARY));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.jitter_min_cps)
                                    .range(MIN_CPS..=MAX_CPS)
                                    .speed(0.5)
                                    .max_decimals(1)
                                    .suffix(t.cps_suffix),
                            )
                            .changed();
                        ui.label(RichText::new(t.max_label).size(11.5).color(TEXT_SECONDARY));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.jitter_max_cps)
                                    .range(MIN_CPS..=MAX_CPS)
                                    .speed(0.5)
                                    .max_decimals(1)
                                    .suffix(t.cps_suffix),
                            )
                            .changed();
                    }
                });

                ui.add_space(4.0);

                // Smooth Ramp CPS
                ui.horizontal(|ui| {
                    changed |= toggle_pill(ui, &mut cfg.ramp_enabled, t.ramp, accent)
                        .on_hover_text(t.ramp_hover)
                        .changed();
                    if cfg.ramp_enabled {
                        ui.label(RichText::new(t.ramp_start).size(11.5).color(TEXT_SECONDARY));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.ramp_start_cps)
                                    .range(MIN_CPS..=MAX_CPS)
                                    .speed(0.5)
                                    .max_decimals(1)
                                    .suffix(t.cps_suffix),
                            )
                            .changed();

                        ui.label(RichText::new(t.ramp_time).size(11.5).color(TEXT_SECONDARY));
                        let mut secs = (cfg.ramp_duration_ms / 1000.0).clamp(0.05, 60.0);
                        if ui
                            .add(
                                egui::DragValue::new(&mut secs)
                                    .range(0.05..=60.0)
                                    .speed(0.05)
                                    .max_decimals(2)
                                    .suffix(" s"),
                            )
                            .changed()
                        {
                            cfg.ramp_duration_ms = (secs * 1000.0).clamp(50.0, 60_000.0);
                            changed = true;
                        }

                        changed |= segmented_choice(
                            ui,
                            &mut cfg.ramp_curve,
                            &[
                                (RampCurve::Linear, t.ramp_linear),
                                (RampCurve::EaseOut, t.ramp_ease_out),
                            ],
                            accent,
                        );
                    }
                });

                ui.add_space(4.0);

                // Duty Cycle / Hold %
                ui.horizontal(|ui| {
                    changed |= toggle_pill(ui, &mut cfg.duty_enabled, t.duty_cycle, accent)
                        .on_hover_text(t.duty_cycle_hover)
                        .changed();
                    if cfg.duty_enabled {
                        let mut min_pct = (cfg.duty_min * 100.0).round();
                        let mut max_pct = (cfg.duty_max * 100.0).round();
                        let min_resp = ui.add(
                            egui::DragValue::new(&mut min_pct)
                                .range(1.0..=95.0)
                                .speed(0.5)
                                .suffix("%"),
                        );
                        ui.label(RichText::new("–").size(11.5).color(TEXT_MUTED));
                        let max_resp = ui.add(
                            egui::DragValue::new(&mut max_pct)
                                .range(1.0..=95.0)
                                .speed(0.5)
                                .suffix("%"),
                        );
                        if min_resp.changed() || max_resp.changed() {
                            cfg.duty_min = (min_pct / 100.0).clamp(0.01, 0.95);
                            cfg.duty_max = (max_pct / 100.0).clamp(0.01, 0.95);
                            changed = true;
                        }
                    }
                });

                ui.add_space(4.0);

                // Burst & Spike Pauses
                ui.horizontal(|ui| {
                    changed |= toggle_pill(ui, &mut cfg.burst_enabled, t.burst, accent)
                        .on_hover_text(t.burst_hover)
                        .changed();
                    if cfg.burst_enabled {
                        ui.label(RichText::new(t.burst_clicks).size(11.5).color(TEXT_SECONDARY));
                        changed |= ui
                            .add(egui::DragValue::new(&mut cfg.burst_clicks).range(1..=10))
                            .changed();
                        ui.label(RichText::new(t.burst_gap).size(11.5).color(TEXT_SECONDARY));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.burst_gap_ms)
                                    .range(0.0..=500.0)
                                    .speed(1.0)
                                    .suffix(" ms"),
                            )
                            .changed();
                    }
                });

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    changed |= toggle_pill(ui, &mut cfg.spike_enabled, t.spike, accent)
                        .on_hover_text(t.spike_hover)
                        .changed();
                    if cfg.spike_enabled {
                        let mut chance_pct = (cfg.spike_chance * 100.0).round();
                        if ui
                            .add(
                                egui::DragValue::new(&mut chance_pct)
                                    .range(0.0..=100.0)
                                    .speed(0.5)
                                    .suffix("%"),
                            )
                            .changed()
                        {
                            cfg.spike_chance = (chance_pct / 100.0).clamp(0.0, 1.0);
                            changed = true;
                        }
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.spike_min_ms)
                                    .range(0.0..=5000.0)
                                    .speed(2.0)
                                    .suffix(" ms"),
                            )
                            .changed();
                        ui.label(RichText::new("–").size(11.5).color(TEXT_MUTED));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.spike_max_ms)
                                    .range(0.0..=5000.0)
                                    .speed(2.0)
                                    .suffix(" ms"),
                            )
                            .changed();
                    }
                });
            });
        });

        ui.add_space(7.0);

        // Profiles Card
        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.profiles).size(12.0).color(TEXT_SECONDARY));

                let selected_label = cfg
                    .active_profile
                    .clone()
                    .unwrap_or_else(|| t.profile_custom.to_owned());

                let mut apply_idx: Option<usize> = None;
                egui::ComboBox::from_id_salt("profile_select")
                    .selected_text(selected_label)
                    .width(105.0)
                    .show_ui(ui, |ui| {
                        for (idx, profile) in cfg.profiles.iter().enumerate() {
                            let is_sel =
                                cfg.active_profile.as_deref() == Some(profile.name.as_str());
                            if ui.selectable_label(is_sel, &profile.name).clicked() {
                                apply_idx = Some(idx);
                            }
                        }
                    });
                if let Some(idx) = apply_idx {
                    if cfg.apply_profile(idx) {
                        self.profile_name_input = cfg.active_profile.clone().unwrap_or_default();
                        changed = true;
                    }
                }

                ui.add(
                    egui::TextEdit::singleline(&mut self.profile_name_input)
                        .hint_text(t.profile_hint)
                        .desired_width(96.0),
                );

                if mini_button(ui, t.save, accent).clicked()
                    && !self.profile_name_input.trim().is_empty()
                {
                    cfg.save_profile(&self.profile_name_input);
                    changed = true;
                }

                let active_idx = cfg
                    .active_profile
                    .as_deref()
                    .and_then(|name| cfg.profiles.iter().position(|p| p.name == name));
                if let Some(idx) = active_idx {
                    if cfg.profiles.len() > 1 && mini_button(ui, t.delete, TEXT_SECONDARY).clicked()
                    {
                        cfg.delete_profile(idx);
                        changed = true;
                    }
                }
            });
        });

        changed
    }

    fn draw_appearance_tab(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        cfg: &mut Config,
        t: &Strings,
        card_bg: Color32,
        accent: Color32,
    ) -> bool {
        let mut changed = false;

        // 4. Window & Tray Settings
        section_card(ui, card_bg, t.section_window_tray, |ui| {
            changed |= ui
                .checkbox(&mut cfg.minimize_to_tray_on_close, t.minimize_to_tray)
                .on_hover_text(t.minimize_to_tray_hover)
                .changed();
            ui.add_space(3.0);
            changed |= ui
                .checkbox(&mut cfg.start_minimized_to_tray, t.start_minimized)
                .on_hover_text(t.start_minimized_hover)
                .changed();
        });

        ui.add_space(7.0);

        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(t.language)
                        .size(12.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    changed |= segmented_choice(
                        ui,
                        &mut cfg.language,
                        &[(Language::En, "English"), (Language::Ru, "Русский")],
                        accent,
                    );
                });
            });
        });

        ui.add_space(7.0);

        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(t.background)
                    .size(12.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                let choosing = self.file_picker_rx.is_some();
                let pick_text = if choosing { t.dialog_open } else { t.choose_bg };
                if ui
                    .add_enabled(
                        !choosing,
                        egui::Button::new(pick_text).corner_radius(CornerRadius::same(5)),
                    )
                    .clicked()
                {
                    self.open_background_picker(FilePickerTarget::MainBg, ctx);
                }

                if ui
                    .add_enabled(
                        cfg.background_path.is_some(),
                        egui::Button::new(t.clear).corner_radius(CornerRadius::same(5)),
                    )
                    .clicked()
                {
                    self.background.clear();
                    cfg.background_path = None;
                    changed = true;
                }
            });

            ui.add_space(4.0);
            let file_label = cfg
                .background_path
                .as_ref()
                .and_then(|p| p.file_name())
                .map_or_else(
                    || t.solid_bg.to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
            let status_suffix = if self.background.is_loading() {
                format!(" — {}", t.status_decoding)
            } else if let Some(err) = self.background.last_error() {
                format!(" — {}: {err}", t.status_error)
            } else if self.background.is_animated() {
                format!(
                    " — {} ({} {})",
                    t.status_gif,
                    self.background.frame_count(),
                    t.status_frames
                )
            } else if self.background.frame_count() == 1 {
                format!(" — {}", t.status_static)
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!("{file_label}{status_suffix}"))
                    .size(11.0)
                    .color(TEXT_SECONDARY),
            );
        });

        ui.add_space(7.0);

        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(t.surface_contrast)
                    .size(12.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new(t.bg_dimming).size(12.0).color(TEXT_SECONDARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:.0}%", cfg.background_dimming * 100.0))
                            .size(11.5)
                            .color(accent),
                    );
                });
            });
            changed |= ui
                .add(egui::Slider::new(&mut cfg.background_dimming, 0.0..=0.95).show_value(false))
                .changed();

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.panel_opacity).size(12.0).color(TEXT_SECONDARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:.0}%", cfg.panel_opacity * 100.0))
                            .size(11.5)
                            .color(accent),
                    );
                });
            });
            changed |= ui
                .add(egui::Slider::new(&mut cfg.panel_opacity, 0.45..=1.0).show_value(false))
                .changed();
        });

        ui.add_space(7.0);

        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(t.accent_color)
                    .size(12.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                changed |= ui.color_edit_button_srgb(&mut cfg.accent_color).changed();
                ui.add_space(6.0);
                for (name, rgb) in ACCENT_SWATCHES {
                    let swatch_color = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    let selected = cfg.accent_color == rgb;
                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(4), swatch_color);
                    if selected {
                        ui.painter().rect_stroke(
                            rect.expand(1.5),
                            CornerRadius::same(5),
                            Stroke::new(1.5, TEXT_PRIMARY),
                            StrokeKind::Outside,
                        );
                    }
                    if resp.on_hover_text(name).clicked() {
                        cfg.accent_color = rgb;
                        changed = true;
                    }
                }
            });
        });

        changed
    }
}

impl MesClickerApp {
    #[allow(clippy::too_many_arguments)]
    fn draw_overlay_tab(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        cfg: &mut Config,
        t: &Strings,
        card_bg: Color32,
        accent: Color32,
        left_cps: f64,
        right_cps: f64,
    ) -> bool {
        let mut changed = false;

        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                changed |=
                    toggle_pill(ui, &mut cfg.overlay.enabled, t.overlay_enable, accent).changed();
                ui.add_space(6.0);

                let move_label = if cfg.overlay.locked {
                    t.overlay_unlock
                } else {
                    t.overlay_lock
                };
                let unlocked = !cfg.overlay.locked;
                let move_btn = egui::Button::new(
                    RichText::new(move_label)
                        .size(11.5)
                        .color(if unlocked { TEXT_PRIMARY } else { TEXT_SECONDARY }),
                )
                .fill(if unlocked {
                    accent.gamma_multiply(0.24)
                } else {
                    SURFACE_CTRL
                })
                .stroke(Stroke::new(1.0, if unlocked { accent } else { BORDER_SUBTLE }))
                .corner_radius(CornerRadius::same(5))
                .min_size(Vec2::new(124.0, 22.0));
                if ui.add(move_btn).clicked() {
                    cfg.overlay.locked = !cfg.overlay.locked;
                    changed = true;
                }

                if mini_button(ui, t.overlay_reset_pos, TEXT_SECONDARY).clicked() {
                    cfg.overlay.pos = [24.0, 24.0];
                    changed = true;
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.overlay_counters).size(12.0).color(TEXT_SECONDARY));
                changed |= segmented_choice(
                    ui,
                    &mut cfg.overlay.display,
                    &[
                        (OverlayDisplay::Both, t.overlay_both),
                        (OverlayDisplay::LeftOnly, t.btn_lmb),
                        (OverlayDisplay::RightOnly, t.btn_rmb),
                    ],
                    accent,
                );
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                changed |=
                    toggle_pill(ui, &mut cfg.overlay.show_border, t.overlay_border, accent)
                        .changed();
                ui.add_space(6.0);
                changed |= toggle_pill(
                    ui,
                    &mut cfg.overlay.highlight_on_active,
                    t.overlay_highlight,
                    accent,
                )
                .changed();
            });
        });

        ui.add_space(7.0);

        // Size, Font & Transparency Card
        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());

            ui.horizontal(|ui| {
                changed |=
                    toggle_pill(ui, &mut cfg.overlay.auto_size, t.overlay_auto_size, accent)
                        .on_hover_text(t.overlay_auto_size_hover)
                        .changed();

                if !cfg.overlay.auto_size {
                    ui.add_space(6.0);
                    ui.label(RichText::new(t.overlay_width).size(11.5).color(TEXT_SECONDARY));
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut cfg.overlay.width)
                                .range(60.0..=800.0)
                                .speed(1.0)
                                .max_decimals(0)
                                .suffix(" px"),
                        )
                        .changed();

                    ui.label(RichText::new(t.overlay_height).size(11.5).color(TEXT_SECONDARY));
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut cfg.overlay.height)
                                .range(24.0..=400.0)
                                .speed(1.0)
                                .max_decimals(0)
                                .suffix(" px"),
                        )
                        .changed();
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.font_size).size(12.0).color(TEXT_SECONDARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:.0} px", cfg.overlay.font_size))
                            .size(11.5)
                            .color(accent),
                    );
                });
            });
            changed |= ui
                .add(
                    egui::Slider::new(&mut cfg.overlay.font_size, 10.0..=48.0)
                        .show_value(false)
                        .step_by(1.0),
                )
                .changed();

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.overlay_opacity).size(12.0).color(TEXT_SECONDARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:.0}%", cfg.overlay.opacity * 100.0))
                            .size(11.5)
                            .color(accent),
                    );
                });
            });
            changed |= ui
                .add(egui::Slider::new(&mut cfg.overlay.opacity, 0.10..=1.0).show_value(false))
                .changed();

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.bg_opacity).size(12.0).color(TEXT_SECONDARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:.0}%", cfg.overlay.bg_opacity * 100.0))
                            .size(11.5)
                            .color(accent),
                    );
                });
            });
            changed |= ui
                .add(egui::Slider::new(&mut cfg.overlay.bg_opacity, 0.0..=1.0).show_value(false))
                .changed();

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.text_color).size(12.0).color(TEXT_SECONDARY));
                changed |= ui.color_edit_button_srgb(&mut cfg.overlay.text_color).changed();
                ui.add_space(10.0);
                ui.label(RichText::new(t.format_label).size(12.0).color(TEXT_SECONDARY));
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut cfg.overlay.text_format)
                            .desired_width(140.0),
                    )
                    .on_hover_text(t.format_hover)
                    .changed();
            });
        });

        ui.add_space(7.0);

        // Overlay Background Photo / GIF Card
        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(t.overlay_bg)
                    .size(12.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                let choosing = self.file_picker_rx.is_some();
                let pick_text = if choosing { t.dialog_open } else { t.choose_bg };
                if ui
                    .add_enabled(
                        !choosing,
                        egui::Button::new(pick_text).corner_radius(CornerRadius::same(5)),
                    )
                    .clicked()
                {
                    self.open_background_picker(FilePickerTarget::OverlayBg, ctx);
                }

                if ui
                    .add_enabled(
                        cfg.overlay.background_path.is_some(),
                        egui::Button::new(t.clear).corner_radius(CornerRadius::same(5)),
                    )
                    .clicked()
                {
                    self.overlay.clear_background();
                    cfg.overlay.background_path = None;
                    changed = true;
                }

                let file_label = cfg
                    .overlay
                    .background_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map_or_else(
                        || t.solid_bg.to_owned(),
                        |name| name.to_string_lossy().into_owned(),
                    );
                let status_suffix = if self.overlay.background.is_loading() {
                    format!(" — {}", t.status_decoding)
                } else if let Some(err) = self.overlay.background.last_error() {
                    format!(" — {}: {err}", t.status_error)
                } else if self.overlay.background.is_animated() {
                    format!(
                        " — {} ({} {})",
                        t.status_gif,
                        self.overlay.background.frame_count(),
                        t.status_frames
                    )
                } else if self.overlay.background.frame_count() == 1 {
                    format!(" — {}", t.status_static)
                } else {
                    String::new()
                };
                ui.label(
                    RichText::new(format!("{file_label}{status_suffix}"))
                        .size(11.0)
                        .color(TEXT_SECONDARY),
                );
            });

            if cfg.overlay.background_path.is_some() {
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(t.bg_dimming).size(11.5).color(TEXT_SECONDARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{:.0}%",
                                cfg.overlay.background_dimming * 100.0
                            ))
                            .size(11.5)
                            .color(accent),
                        );
                    });
                });
                changed |= ui
                    .add(
                        egui::Slider::new(&mut cfg.overlay.background_dimming, 0.0..=0.95)
                            .show_value(false),
                    )
                    .changed();
            }
        });

        ui.add_space(7.0);

        // Live Preview Card
        card_frame(card_bg).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let status_label = if !cfg.overlay.enabled {
                t.overlay_disabled.to_owned()
            } else if cfg.overlay.locked {
                format!(
                    "{} · {:.0}, {:.0}",
                    t.overlay_clickthrough, cfg.overlay.pos[0], cfg.overlay.pos[1]
                )
            } else {
                format!(
                    "{} · {:.0}, {:.0}",
                    t.overlay_unlocked, cfg.overlay.pos[0], cfg.overlay.pos[1]
                )
            };

            ui.horizontal(|ui| {
                ui.label(RichText::new(t.preview).size(12.0).color(TEXT_SECONDARY));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(status_label).size(10.5).color(TEXT_MUTED));
                });
            });
            ui.add_space(4.0);

            let preview_text = cfg.overlay.format_text(left_cps, right_cps);
            let overall = cfg.overlay.opacity.clamp(0.10, 1.0);
            let ov_bg_opacity = cfg.overlay.bg_opacity.clamp(0.0, 1.0) * overall;
            let ov_alpha = (ov_bg_opacity * 255.0).round() as u8;
            let ov_fill = Color32::from_rgba_unmultiplied(10, 10, 12, ov_alpha);
            let text_alpha = (overall * 255.0).round() as u8;
            let ov_color = Color32::from_rgba_unmultiplied(
                cfg.overlay.text_color[0],
                cfg.overlay.text_color[1],
                cfg.overlay.text_color[2],
                text_alpha,
            );

            let desired_size = if cfg.overlay.auto_size {
                let galley = ctx.fonts_mut(|fonts| {
                    fonts.layout_no_wrap(
                        preview_text.clone(),
                        FontId::proportional(cfg.overlay.font_size),
                        ov_color,
                    )
                });
                (galley.size() + Vec2::new(22.0, 12.0)).max(Vec2::new(60.0, 26.0))
            } else {
                Vec2::new(
                    cfg.overlay.width.min(ui.available_width()),
                    cfg.overlay.height.min(180.0),
                )
            };

            let (preview_rect, _) = ui.allocate_exact_size(desired_size, Sense::hover());
            let rounding = CornerRadius::same(7);
            let painted_img = self.overlay.background.paint_rounded(
                ctx,
                ui.painter(),
                preview_rect,
                rounding,
                cfg.overlay.background_dimming,
                ov_bg_opacity,
            );
            if !painted_img && ov_alpha > 0 {
                ui.painter().rect_filled(preview_rect, rounding, ov_fill);
            }
            if cfg.overlay.show_border {
                let border_col = Color32::from_rgba_unmultiplied(
                    255,
                    255,
                    255,
                    (36.0 * overall).round() as u8,
                );
                ui.painter().rect_stroke(
                    preview_rect,
                    rounding,
                    Stroke::new(1.0, border_col),
                    StrokeKind::Inside,
                );
            }
            ui.painter().text(
                preview_rect.center(),
                egui::Align2::CENTER_CENTER,
                preview_text,
                FontId::proportional(cfg.overlay.font_size),
                ov_color,
            );
        });

        changed
    }
}

fn draw_topbar(
    ui: &mut Ui,
    ctx: &egui::Context,
    bg: Color32,
    accent: Color32,
    active: bool,
) -> TopbarAction {
    let topbar_height = 34.0;
    let (bar_rect, bar_resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), topbar_height),
        Sense::click_and_drag(),
    );

    ui.painter().rect_filled(bar_rect, 0.0, bg);
    ui.painter().line_segment(
        [
            Pos2::new(bar_rect.min.x, bar_rect.max.y),
            Pos2::new(bar_rect.max.x, bar_rect.max.y),
        ],
        Stroke::new(1.0, BORDER_SUBTLE),
    );

    let btn_size = Vec2::new(34.0, topbar_height);
    let close_rect = Rect::from_min_size(
        Pos2::new(bar_rect.max.x - btn_size.x, bar_rect.min.y),
        btn_size,
    );
    let min_rect = Rect::from_min_size(
        Pos2::new(close_rect.min.x - btn_size.x, bar_rect.min.y),
        btn_size,
    );

    let min_resp = ui.interact(min_rect, ui.scope_id().with("tb_min"), Sense::click());
    let close_resp = ui.interact(close_rect, ui.scope_id().with("tb_close"), Sense::click());

    if min_resp.hovered() {
        ui.painter()
            .rect_filled(min_rect, 0.0, Color32::from_rgba_unmultiplied(255, 255, 255, 16));
    }
    if close_resp.hovered() {
        ui.painter()
            .rect_filled(close_rect, 0.0, Color32::from_rgba_unmultiplied(190, 62, 68, 175));
    }

    let mc = min_rect.center();
    ui.painter().line_segment(
        [Pos2::new(mc.x - 5.0, mc.y + 1.0), Pos2::new(mc.x + 5.0, mc.y + 1.0)],
        Stroke::new(1.3, TEXT_SECONDARY),
    );

    let cc = close_rect.center();
    let cross_color = if close_resp.hovered() {
        TEXT_PRIMARY
    } else {
        TEXT_SECONDARY
    };
    ui.painter().line_segment(
        [Pos2::new(cc.x - 4.5, cc.y - 4.5), Pos2::new(cc.x + 4.5, cc.y + 4.5)],
        Stroke::new(1.3, cross_color),
    );
    ui.painter().line_segment(
        [Pos2::new(cc.x + 4.5, cc.y - 4.5), Pos2::new(cc.x - 4.5, cc.y + 4.5)],
        Stroke::new(1.3, cross_color),
    );

    let dot_pos = Pos2::new(bar_rect.min.x + 16.0, bar_rect.center().y);
    ui.painter().circle_filled(
        dot_pos,
        3.5,
        if active { ACTIVE_GREEN } else { accent },
    );
    ui.painter().text(
        Pos2::new(bar_rect.min.x + 28.0, bar_rect.center().y),
        egui::Align2::LEFT_CENTER,
        "MESCLICKER",
        FontId::proportional(12.0),
        TEXT_PRIMARY,
    );

    if min_resp.clicked() {
        TopbarAction::Minimize
    } else if close_resp.clicked() {
        TopbarAction::CloseOrTray
    } else if bar_resp.is_pointer_button_down_on()
        && !min_resp.hovered()
        && !close_resp.hovered()
    {
        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        TopbarAction::None
    } else {
        TopbarAction::None
    }
}

fn draw_tab_bar(
    ui: &mut Ui,
    current: &mut Tab,
    language: &mut Language,
    t: &Strings,
    accent: Color32,
) -> bool {
    let mut lang_changed = false;
    ui.horizontal(|ui| {
        ui.add_space(14.0);
        Frame::NONE
            .fill(Color32::from_rgb(17, 18, 23))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(3))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (tab, label) in [
                    (Tab::Clicker, t.tab_clicker),
                    (Tab::Overlay, t.tab_overlay),
                    (Tab::Appearance, t.tab_appearance),
                ] {
                    let selected = *current == tab;
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .size(12.0)
                            .color(if selected { TEXT_PRIMARY } else { TEXT_SECONDARY }),
                    )
                    .fill(if selected {
                        accent.gamma_multiply(0.20)
                    } else {
                        Color32::TRANSPARENT
                    })
                    .stroke(if selected {
                        Stroke::new(1.0, accent.gamma_multiply(0.65))
                    } else {
                        Stroke::NONE
                    })
                    .corner_radius(CornerRadius::same(4))
                    .min_size(Vec2::new(82.0, 22.0));

                    if ui.add(btn).clicked() {
                        *current = tab;
                    }
                }
            });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(14.0);
            lang_changed = segmented_choice(
                ui,
                language,
                &[(Language::En, "EN"), (Language::Ru, "RU")],
                accent,
            );
        });
    });
    lang_changed
}

fn section_card(
    ui: &mut Ui,
    bg: Color32,
    title: &str,
    add_contents: impl FnOnce(&mut Ui),
) {
    card_frame(bg).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(
            RichText::new(title)
                .size(11.0)
                .strong()
                .color(TEXT_SECONDARY),
        );
        ui.add_space(5.0);
        add_contents(ui);
    });
}

fn card_frame(bg: Color32) -> Frame {
    Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 9))
}

fn toggle_pill(ui: &mut Ui, value: &mut bool, label: &str, accent: Color32) -> Response {
    let fill = if *value {
        accent.gamma_multiply(0.22)
    } else {
        SURFACE_CTRL
    };
    let stroke = Stroke::new(1.0, if *value { accent } else { BORDER_SUBTLE });
    let text_color = if *value { TEXT_PRIMARY } else { TEXT_SECONDARY };

    let resp = ui.add(
        egui::Button::new(RichText::new(label).size(11.5).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(5))
            .min_size(Vec2::new(56.0, 22.0)),
    );
    if resp.clicked() {
        *value = !*value;
    }
    resp
}

fn mini_button(ui: &mut Ui, label: &str, text_color: Color32) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(11.5).color(text_color))
            .fill(SURFACE_CTRL)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(5))
            .min_size(Vec2::new(40.0, 22.0)),
    )
}

fn segmented_choice<T: PartialEq + Copy>(
    ui: &mut Ui,
    value: &mut T,
    options: &[(T, &str)],
    accent: Color32,
) -> bool {
    let mut changed = false;
    ui.spacing_mut().item_spacing.x = 3.0;
    for (opt, label) in options {
        let selected = *value == *opt;
        let resp = ui.add(
            egui::Button::new(
                RichText::new(*label)
                    .size(11.5)
                    .color(if selected { TEXT_PRIMARY } else { TEXT_SECONDARY }),
            )
            .fill(if selected {
                accent.gamma_multiply(0.24)
            } else {
                SURFACE_CTRL
            })
            .stroke(Stroke::new(1.0, if selected { accent } else { BORDER_SUBTLE }))
            .corner_radius(CornerRadius::same(4))
            .min_size(Vec2::new(42.0, 22.0)),
        );
        if resp.clicked() && !selected {
            *value = *opt;
            changed = true;
        }
    }
    changed
}

enum BindCapture {
    Cancelled,
    Cleared,
    Bound(Hotkey),
}

fn poll_hotkey_capture(
    wait_lmb_release: &mut bool,
    started_at: Instant,
    mouse: &PhysicalMouseState,
) -> Option<BindCapture> {
    if *wait_lmb_release {
        let lmb_still_down = mouse.is_down(0x01).unwrap_or(false);
        if !lmb_still_down && started_at.elapsed() >= Duration::from_millis(140) {
            *wait_lmb_release = false;
        }
        return None;
    }

    if is_vk_down(0x1B) {
        return Some(BindCapture::Cancelled);
    }

    if is_vk_down(0x08) || is_vk_down(0x2E) {
        return Some(BindCapture::Cleared);
    }

    for vk in [0x01u16, 0x02, 0x04, 0x05, 0x06] {
        if mouse.is_down(vk) == Some(true) {
            return Some(BindCapture::Bound(Hotkey(vk)));
        }
    }

    for vk in 0xA0u16..=0xA5 {
        if is_vk_down(vk) {
            return Some(BindCapture::Bound(Hotkey(vk)));
        }
    }

    for vk in 1u16..=254 {
        if matches!(vk, 0x01..=0x06 | 0x08 | 0x10..=0x12 | 0x1B | 0x2E | 0xA0..=0xA5 | 0xE7) {
            continue;
        }
        if is_vk_down(vk) {
            return Some(BindCapture::Bound(Hotkey(vk)));
        }
    }

    for vk in [0x10u16, 0x11, 0x12] {
        if is_vk_down(vk) {
            return Some(BindCapture::Bound(Hotkey(vk)));
        }
    }

    None
}

fn is_vk_down(vk: u16) -> bool {
    unsafe { (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0 }
}

fn apply_base_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.global_style_mut(|style| {
        style.visuals = egui::Visuals::dark();
        style.visuals.window_fill = BG_BASE;
        style.visuals.panel_fill = BG_BASE;
        style.visuals.extreme_bg_color = Color32::from_rgb(15, 16, 20);
        style.visuals.faint_bg_color = Color32::from_rgb(20, 22, 27);
        style.visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(18, 19, 24);
        style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
        style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        style.visuals.widgets.inactive.bg_fill = SURFACE_CTRL;
        style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
        style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(31, 34, 42);
        style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVER);
        style.visuals.widgets.active.bg_fill = Color32::from_rgb(38, 42, 52);
        style.spacing.item_spacing = Vec2::new(6.0, 5.0);
        style.spacing.slider_width = 180.0;
    });
}

fn save_color_image_png(
    image: &ColorImage,
    path: &std::path::Path,
) -> Result<image::RgbaImage, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
    }

    let w = image.size[0] as u32;
    let h = image.size[1] as u32;
    let mut raw = Vec::with_capacity(image.pixels.len() * 4);
    for px in &image.pixels {
        let [r, g, b, a] = px.to_srgba_unmultiplied();
        raw.extend_from_slice(&[r, g, b, a]);
    }

    let rgba = image::RgbaImage::from_raw(w, h, raw)
        .ok_or_else(|| "screenshot buffer size mismatch".to_owned())?;
    rgba.save_with_format(path, image::ImageFormat::Png)
        .map_err(|e| format!("save PNG failed: {e}"))?;
    Ok(rgba)
}

fn save_collage(images: &[image::RgbaImage], path: &std::path::Path) -> Result<(), String> {
    if images.is_empty() {
        return Err("no captured screenshots to compose".to_owned());
    }

    let (panel_w, panel_h) = images[0].dimensions();
    let gap = 16u32;
    let count = images.len() as u32;
    let total_w = count * panel_w + (count + 1) * gap;
    let total_h = panel_h + 2 * gap;

    let mut canvas = image::RgbaImage::from_pixel(total_w, total_h, image::Rgba([10, 10, 12, 255]));
    for (idx, img) in images.iter().enumerate() {
        let x = gap + (idx as u32) * (panel_w + gap);
        canvas
            .copy_from(img, x, gap)
            .map_err(|e| format!("compose collage failed: {e}"))?;
    }

    canvas
        .save_with_format(path, image::ImageFormat::Png)
        .map_err(|e| format!("save collage failed: {e}"))?;
    Ok(())
}

impl Drop for MesClickerApp {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}
