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
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

use crate::background::BackgroundManager;
use crate::config::{ClickButton, ClickMode, Config, Hotkey, Language, OverlayDisplay};
use crate::cps::{CpsCounter, PhysicalMouseState};
use crate::engine::Engine;
use crate::i18n::{self, Strings};
use crate::overlay::OverlayState;

const BG_BASE: Color32 = Color32::from_rgb(10, 10, 12);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(240, 241, 244);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(142, 146, 156);
const TEXT_MUTED: Color32 = Color32::from_rgb(96, 100, 110);
const BORDER_SUBTLE: Color32 = Color32::from_rgba_premultiplied(255, 255, 255, 22);
const ACTIVE_GREEN: Color32 = Color32::from_rgb(112, 204, 152);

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

    /// Advances screenshot capture across all 3 tabs and returns `true` when
    /// all images (including the `preview.png` collage) are finished.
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

            let (tab_name, file_name) = SCREENSHOT_STEPS[self.step];
            let _ = tab_name;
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
    tab: Tab,
    listening_for_bind: bool,
    bind_wait_lmb_release: bool,
    capture_started_at: Instant,
    profile_name_input: String,
    file_picker_rx: Option<Receiver<Option<PathBuf>>>,
    dirty_since: Option<Instant>,
    theme_applied: bool,
    wake_installed: bool,
    screenshot: Option<ScreenshotRunner>,
}

impl MesClickerApp {
    pub fn new(
        _cc: &eframe::CreationContext<'_>,
        config: Arc<Mutex<Config>>,
        engine: Engine,
        cps: CpsCounter,
        screenshot_dir: Option<PathBuf>,
        screenshot_failed: Arc<AtomicBool>,
    ) -> Self {
        let (overlay_state, active_profile) = {
            let cfg = config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut ov = OverlayState::default();
            ov.sync_from_config(&cfg.overlay);
            (ov, cfg.active_profile.clone().unwrap_or_default())
        };

        let screenshot = screenshot_dir.map(|dir| ScreenshotRunner::new(dir, screenshot_failed));

        Self {
            config,
            engine,
            cps,
            overlay: overlay_state,
            background: BackgroundManager::default(),
            tab: Tab::Clicker,
            listening_for_bind: false,
            bind_wait_lmb_release: false,
            capture_started_at: Instant::now(),
            profile_name_input: active_profile,
            file_picker_rx: None,
            dirty_since: None,
            theme_applied: false,
            wake_installed: false,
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
            let blocked = self
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .blocked_side_vk();
            self.cps.set_blocked_side_vk(blocked);
            self.wake_installed = true;
        }

        let configured_bg = self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .background_path
            .clone();
        self.background
            .sync_initial(configured_bg.as_deref(), ctx);
    }

    fn poll_file_picker(&mut self, ctx: &egui::Context) -> bool {
        let Some(rx) = &self.file_picker_rx else {
            return false;
        };
        let Ok(picked) = rx.try_recv() else {
            return false;
        };

        self.file_picker_rx = None;
        if let Some(path) = picked {
            self.background.load(path.clone(), ctx);
            let mut cfg = self
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cfg.background_path = Some(path);
            return true;
        }
        false
    }

    fn open_background_picker(&mut self, ctx: &egui::Context) {
        if self.file_picker_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.file_picker_rx = Some(rx);
        let repaint_ctx = ctx.clone();

        thread::Builder::new()
            .name("mesclicker-file-dialog".to_owned())
            .spawn(move || {
                let picked = rfd::FileDialog::new()
                    .set_title("Select Background Image or GIF")
                    .add_filter("Images & GIF", &["png", "jpg", "jpeg", "webp", "gif"])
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
}

impl eframe::App for MesClickerApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Keep secondary transparent viewports (the CPS overlay) clear to alpha 0
        // while the main window paints its opaque BG_BASE background.
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.install_runtime_hooks(&ctx);
        let closing = ctx.input(|i| i.viewport().close_requested());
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
            }
        }

        let mut cfg = self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        let accent = Color32::from_rgb(cfg.accent_color[0], cfg.accent_color[1], cfg.accent_color[2]);
        ctx.global_style_mut(|style| {
            style.visuals.selection.bg_fill = accent.gamma_multiply(0.35);
            style.visuals.selection.stroke = Stroke::new(1.0, accent);
        });
        let panel_alpha = (cfg.panel_opacity.clamp(0.25, 1.0) * 255.0).round() as u8;
        let card_bg = Color32::from_rgba_unmultiplied(17, 18, 22, panel_alpha);
        let topbar_bg = Color32::from_rgba_unmultiplied(12, 13, 16, panel_alpha.max(210));
        let dimming = cfg.background_dimming;

        let is_screenshot = self.screenshot.is_some();
        if let Some(runner) = &self.screenshot {
            self.tab = runner.current_tab();
        }

        let active = self.engine.is_active();
        let clicks = self.engine.clicks_done();
        let limit_reached = self.engine.click_limit_reached();
        let reading = if is_screenshot {
            crate::cps::CpsReading {
                left: 14.0,
                right: 0.0,
            }
        } else {
            self.cps.current()
        };

        let mut minimize_requested = false;
        let t = i18n::tr(cfg.language);

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG_BASE))
            .show(ui, |ui| {
                let outer_rect = ui.max_rect();
                if !minimized && !closing {
                    self.background
                        .update_and_paint(&ctx, ui.painter(), outer_rect, dimming);
                }

                ui.painter().rect_stroke(
                    outer_rect.shrink(0.5),
                    0.0,
                    Stroke::new(1.0, BORDER_SUBTLE),
                    StrokeKind::Inside,
                );

                minimize_requested = draw_topbar(ui, &ctx, topbar_bg, accent, active);

                ui.add_space(6.0);
                changed |= draw_tab_bar(ui, &mut self.tab, &mut cfg.language, t, accent, card_bg);
                ui.add_space(8.0);

                let content_rect = ui.available_rect_before_wrap().shrink2(Vec2::new(12.0, 0.0));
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
                                        reading.left,
                                        reading.right,
                                        reading.total(),
                                    );
                                }
                                Tab::Overlay => {
                                    changed |= draw_overlay_tab(
                                        ui,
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
                            ui.add_space(10.0);
                        });
                });
            });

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
                closing,
            )
        };
        changed |= overlay_update.changed;

        if changed {
            cfg.sanitize();
            self.overlay.sync_from_config(&cfg.overlay);
            if !self.listening_for_bind {
                self.cps.set_blocked_side_vk(cfg.blocked_side_vk());
            }
            if let Ok(mut guard) = self.config.lock() {
                *guard = cfg;
            }
            self.dirty_since = Some(Instant::now());
        }

        if minimize_requested {
            self.save_now();
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }

        if closing {
            self.engine.set_active(false);
            self.save_now();
            self.cps.shutdown();
            return;
        }

        self.flush_debounced_save();

        // Repaint strictly on demand: active clicking (100ms when visible),
        // hotkey capture / file dialog (16ms), overlay refresh (40 Hz active /
        // 400ms idle), or animated GIF frame timer (only while not minimized).
        let mut desired_repaint: Option<Duration> = overlay_update.next_repaint;
        let urgent = if self.listening_for_bind || self.file_picker_rx.is_some() {
            Some(Duration::from_millis(16))
        } else if active && !minimized {
            Some(Duration::from_millis(100))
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
        left_cps: f64,
        right_cps: f64,
        total_cps: f64,
    ) -> bool {
        let mut changed = false;

        // Status + Hotkey Hero Card
        card_frame(card_bg).show(ui, |ui| {
            ui.horizontal(|ui| {
                let status_color = if active {
                    ACTIVE_GREEN
                } else if limit_reached {
                    Color32::from_rgb(205, 165, 110)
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
                        .size(16.0)
                        .strong()
                        .color(if active { ACTIVE_GREEN } else { TEXT_PRIMARY }),
                );

                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "{} {left_cps:.1} | {} {right_cps:.1} ({total_cps:.1})",
                        t.btn_lmb, t.btn_rmb
                    ))
                    .size(11.0)
                    .color(TEXT_SECONDARY),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let toggle_label = if active { t.btn_stop } else { t.btn_start };
                    let btn = egui::Button::new(
                        RichText::new(toggle_label)
                            .size(12.0)
                            .color(if active { BG_BASE } else { TEXT_PRIMARY }),
                    )
                    .fill(if active { accent } else { Color32::from_rgb(28, 30, 36) })
                    .stroke(Stroke::new(1.0, if active { accent } else { BORDER_SUBTLE }))
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(58.0, 24.0));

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
                    let hk_btn = egui::Button::new(
                        RichText::new(hotkey_text).size(11.5).color(if self.listening_for_bind {
                            accent
                        } else {
                            TEXT_PRIMARY
                        }),
                    )
                    .fill(Color32::from_rgb(22, 24, 29))
                    .stroke(Stroke::new(
                        1.0,
                        if self.listening_for_bind {
                            accent
                        } else {
                            BORDER_SUBTLE
                        },
                    ))
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(92.0, 24.0));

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

            ui.add_space(4.0);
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
                        .color(Color32::from_rgb(205, 165, 110)),
                );
            }
        });

        ui.add_space(6.0);

        // Input & Mode Card
        card_frame(card_bg).show(ui, |ui| {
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
                    changed |= toggle_pill(
                        ui,
                        &mut cfg.disable_in_own_window,
                        t.safe_ui,
                        accent,
                    )
                    .on_hover_text(t.safe_ui_hover)
                    .changed();
                });
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                changed |= toggle_pill(
                    ui,
                    &mut cfg.block_hotkey_in_apps,
                    t.block_hotkey,
                    accent,
                )
                .on_hover_text(t.block_hotkey_hover)
                .changed();
            });
        });

        ui.add_space(6.0);

        // Rate & Timing Card
        card_frame(card_bg).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.target_cps).size(12.0).color(TEXT_PRIMARY));
                ui.add_space(6.0);
                changed |= toggle_pill(ui, &mut cfg.turbo_enabled, t.turbo, accent)
                    .on_hover_text(t.turbo_hover)
                    .changed();

                if cfg.turbo_enabled {
                    ui.add_space(4.0);
                    changed |= toggle_pill(
                        ui,
                        &mut cfg.turbo_uncapped,
                        t.turbo_uncapped,
                        accent,
                    )
                    .on_hover_text(t.turbo_uncapped_hover)
                    .changed();
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let rate_label = if cfg.turbo_enabled && cfg.turbo_uncapped {
                        "MAX".to_owned()
                    } else if cfg.turbo_enabled {
                        format!("{:.0}", cfg.turbo_cps)
                    } else {
                        format!("{:.1}", cfg.cps)
                    };
                    ui.label(RichText::new(rate_label).size(12.0).color(accent));
                });
            });

            if cfg.turbo_enabled {
                ui.add_enabled_ui(!cfg.turbo_uncapped, |ui| {
                    changed |= ui
                        .add(
                            egui::Slider::new(&mut cfg.turbo_cps, 100.0..=5000.0)
                                .show_value(false)
                                .step_by(50.0),
                        )
                        .changed();
                });
            } else {
                changed |= ui
                    .add(
                        egui::Slider::new(&mut cfg.cps, 1.0..=100.0)
                            .show_value(false)
                            .step_by(0.5),
                    )
                    .changed();
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!cfg.turbo_enabled, |ui| {
                    changed |= toggle_pill(ui, &mut cfg.jitter_enabled, t.jitter, accent).changed();
                    ui.add_enabled_ui(cfg.jitter_enabled && !cfg.turbo_enabled, |ui| {
                        ui.label(RichText::new(t.min_label).size(11.5).color(TEXT_SECONDARY));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.jitter_min_cps)
                                    .range(1.0..=100.0)
                                    .speed(0.2)
                                    .suffix(t.cps_suffix),
                            )
                            .changed();
                        ui.label(RichText::new(t.max_label).size(11.5).color(TEXT_SECONDARY));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut cfg.jitter_max_cps)
                                    .range(1.0..=100.0)
                                    .speed(0.2)
                                    .suffix(t.cps_suffix),
                            )
                            .changed();
                    });
                });
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!cfg.turbo_enabled, |ui| {
                    ui.label(RichText::new(t.duty_cycle).size(11.5).color(TEXT_SECONDARY));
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
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut cfg.click_limit)
                                .range(0..=1_000_000)
                                .speed(5.0),
                        )
                        .on_hover_text(t.limit_hover)
                        .changed();
                    ui.label(RichText::new(t.limit_label).size(11.5).color(TEXT_SECONDARY));
                });
            });
        });

        ui.add_space(6.0);

        // Burst & Humanize Card
        card_frame(card_bg).show(ui, |ui| {
            ui.add_enabled_ui(!cfg.turbo_enabled, |ui| {
                ui.horizontal(|ui| {
                    changed |= toggle_pill(ui, &mut cfg.burst_enabled, t.burst, accent).changed();
                    ui.add_enabled_ui(cfg.burst_enabled, |ui| {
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
                    });
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    changed |= toggle_pill(ui, &mut cfg.spike_enabled, t.spike, accent).changed();
                    ui.add_enabled_ui(cfg.spike_enabled, |ui| {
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
                    });
                });
            });
        });

        ui.add_space(6.0);

        // Profiles Card
        card_frame(card_bg).show(ui, |ui| {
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
                        self.profile_name_input =
                            cfg.active_profile.clone().unwrap_or_default();
                        changed = true;
                    }
                }

                ui.add(
                    egui::TextEdit::singleline(&mut self.profile_name_input)
                        .hint_text(t.profile_hint)
                        .desired_width(88.0),
                );

                if mini_button(ui, t.save, accent).clicked()
                    && !self.profile_name_input.trim().is_empty()
                {
                    cfg.save_profile(&self.profile_name_input);
                    changed = true;
                }

                let active_idx = cfg.active_profile.as_deref().and_then(|name| {
                    cfg.profiles.iter().position(|p| p.name == name)
                });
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

        card_frame(card_bg).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.language).size(12.5).strong().color(TEXT_PRIMARY));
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

        ui.add_space(6.0);

        card_frame(card_bg).show(ui, |ui| {
            ui.label(RichText::new(t.background).size(12.5).strong().color(TEXT_PRIMARY));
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
                    self.open_background_picker(ctx);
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

        ui.add_space(6.0);

        card_frame(card_bg).show(ui, |ui| {
            ui.label(RichText::new(t.surface_contrast).size(12.5).strong().color(TEXT_PRIMARY));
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
                .add(egui::Slider::new(&mut cfg.panel_opacity, 0.25..=1.0).show_value(false))
                .changed();
        });

        ui.add_space(6.0);

        card_frame(card_bg).show(ui, |ui| {
            ui.label(RichText::new(t.accent_color).size(12.5).strong().color(TEXT_PRIMARY));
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

fn draw_overlay_tab(
    ui: &mut Ui,
    cfg: &mut Config,
    t: &Strings,
    card_bg: Color32,
    accent: Color32,
    left_cps: f64,
    right_cps: f64,
) -> bool {
    let mut changed = false;

    card_frame(card_bg).show(ui, |ui| {
        ui.horizontal(|ui| {
            changed |= toggle_pill(ui, &mut cfg.overlay.enabled, t.overlay_enable, accent).changed();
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
                Color32::from_rgb(22, 24, 29)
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
            changed |= toggle_pill(ui, &mut cfg.overlay.show_border, t.overlay_border, accent)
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

    ui.add_space(8.0);

    card_frame(card_bg).show(ui, |ui| {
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
                egui::Slider::new(&mut cfg.overlay.font_size, 10.0..=36.0)
                    .show_value(false)
                    .step_by(1.0),
            )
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

    ui.add_space(8.0);

    card_frame(card_bg).show(ui, |ui| {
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
        let ov_alpha = (cfg.overlay.bg_opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let ov_fill = Color32::from_rgba_unmultiplied(10, 10, 12, ov_alpha);
        let ov_color = Color32::from_rgb(
            cfg.overlay.text_color[0],
            cfg.overlay.text_color[1],
            cfg.overlay.text_color[2],
        );

        Frame::NONE
            .fill(ov_fill)
            .stroke(if cfg.overlay.show_border {
                Stroke::new(1.0, BORDER_SUBTLE)
            } else {
                Stroke::NONE
            })
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(12, 7))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(preview_text)
                        .size(cfg.overlay.font_size)
                        .color(ov_color),
                );
            });
    });

    changed
}

fn draw_topbar(
    ui: &mut Ui,
    ctx: &egui::Context,
    bg: Color32,
    accent: Color32,
    active: bool,
) -> bool {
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

    // Reserve right-side window control buttons before dragging check.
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
            .rect_filled(close_rect, 0.0, Color32::from_rgba_unmultiplied(190, 62, 68, 170));
    }

    // Minimalist vector minimize line & close cross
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

    // Title & status dot on the left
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
        return true;
    } else if close_resp.clicked() {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    } else if bar_resp.is_pointer_button_down_on()
        && !min_resp.hovered()
        && !close_resp.hovered()
    {
        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
    }

    false
}

fn draw_tab_bar(
    ui: &mut Ui,
    current: &mut Tab,
    language: &mut Language,
    t: &Strings,
    accent: Color32,
    card_bg: Color32,
) -> bool {
    let mut lang_changed = false;
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        Frame::NONE
            .fill(card_bg)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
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
                        Color32::from_rgba_unmultiplied(255, 255, 255, 18)
                    } else {
                        Color32::TRANSPARENT
                    })
                    .stroke(if selected {
                        Stroke::new(1.0, accent.gamma_multiply(0.7))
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
            ui.add_space(12.0);
            Frame::NONE
                .fill(card_bg)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(3))
                .show(ui, |ui| {
                    lang_changed = segmented_choice(
                        ui,
                        language,
                        &[(Language::En, "EN"), (Language::Ru, "RU")],
                        accent,
                    );
                });
        });
    });
    lang_changed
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
        Color32::from_rgb(22, 24, 29)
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
            .fill(Color32::from_rgb(22, 24, 29))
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
                Color32::from_rgb(20, 22, 27)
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

/// Polls physical mouse flags (`WH_MOUSE_LL`) and WinAPI keyboard state
/// (`GetAsyncKeyState`) across virtual-key codes `1..=254`.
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

    // Physical mouse buttons (LMB, RMB, MMB, MB4, MB5) via hook state.
    for vk in [0x01u16, 0x02, 0x04, 0x05, 0x06] {
        if mouse.is_down(vk) == Some(true) {
            return Some(BindCapture::Bound(Hotkey(vk)));
        }
    }

    // Check left/right-specific modifiers before generic aliases 0x10..=0x12.
    for vk in 0xA0u16..=0xA5 {
        if is_vk_down(vk) {
            return Some(BindCapture::Bound(Hotkey(vk)));
        }
    }

    // Remaining keyboard virtual-key codes in 1..=254.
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
        style.visuals.extreme_bg_color = Color32::from_rgb(14, 15, 19);
        style.visuals.faint_bg_color = Color32::from_rgb(20, 22, 27);
        style.visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(18, 19, 24);
        style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
        style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(24, 26, 32);
        style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
        style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(32, 35, 43);
        style.visuals.widgets.hovered.bg_stroke =
            Stroke::new(1.0, Color32::from_rgba_premultiplied(255, 255, 255, 48));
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
        self.engine.set_active(false);
        self.engine.set_listening_for_bind(false);
        self.save_now();
        self.cps.shutdown();
    }
}
