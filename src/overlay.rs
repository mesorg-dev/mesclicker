//! Independent, watermark-free CPS overlay via `egui` multi-viewport.
//!
//! Renders as a transparent, frameless, always-on-top window hidden from the
//! taskbar. When `locked == true`, `ViewportCommand::MousePassthrough(true)`
//! forwards all clicks to the underlying game/app; when unlocked, a crisp
//! white dashed border lets the user drag it to a new saved position.

use std::time::Duration;

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Frame, Pos2, Sense, Shape, Stroke, StrokeKind, Vec2,
    ViewportBuilder, ViewportCommand, ViewportId,
};

use crate::config::OverlayConfig;
use crate::cps::CpsReading;

const OVERLAY_VIEWPORT_ID: &str = "mesclicker_cps_overlay";
const OVERLAY_TITLE: &str = "MesClicker Overlay";

#[derive(Debug, Default)]
pub struct OverlayState {
    last_passthrough: Option<bool>,
    last_size: Option<[f32; 2]>,
    settled_frames: u8,
}

pub struct OverlayUpdate {
    pub changed: bool,
    pub next_repaint: Option<Duration>,
}

impl OverlayState {
    pub fn sync_from_config(&mut self, _cfg: &OverlayConfig) {}

    /// Shows or hides the immediate overlay viewport and returns whether its
    /// coordinates changed plus the recommended next repaint interval.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        cfg: &mut OverlayConfig,
        accent: Color32,
        engine_active: bool,
        reading: CpsReading,
        closing: bool,
    ) -> OverlayUpdate {
        if !cfg.enabled || closing {
            self.last_passthrough = None;
            self.last_size = None;
            self.settled_frames = 0;
            return OverlayUpdate {
                changed: false,
                next_repaint: None,
            };
        }

        let text = cfg.format_text(reading.left, reading.right);
        let text_color = if cfg.highlight_on_active && engine_active {
            accent
        } else {
            Color32::from_rgb(cfg.text_color[0], cfg.text_color[1], cfg.text_color[2])
        };

        let font_id = FontId::proportional(cfg.font_size);
        let galley = ctx.fonts_mut(|fonts| fonts.layout_no_wrap(text, font_id, text_color));
        let padding = Vec2::new(16.0, 10.0);
        let win_size = (galley.size() + padding).ceil().max(Vec2::new(56.0, 28.0));

        let viewport_id = ViewportId::from_hash_of(OVERLAY_VIEWPORT_ID);
        let builder = ViewportBuilder::default()
            .with_title(OVERLAY_TITLE)
            .with_decorations(false)
            .with_transparent(true)
            .with_visible(true)
            .with_always_on_top()
            .with_taskbar(false)
            .with_resizable(false)
            .with_inner_size(win_size)
            .with_position(Pos2::new(cfg.pos[0], cfg.pos[1]))
            .with_mouse_passthrough(cfg.locked);

        let mut changed = false;
        let is_locked = cfg.locked;
        let bg_alpha = (cfg.bg_opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let show_border = cfg.show_border;
        let highlight_active = cfg.highlight_on_active && engine_active;

        let refresh = if engine_active || reading.total() > 0.0 || !is_locked {
            // ~40 Hz smooth refresh while active, clicking, or repositioning.
            Duration::from_millis(25)
        } else {
            // Economical idle poll when CPS is 0 to minimize game CPU/GPU load.
            Duration::from_millis(400)
        };

        ctx.show_viewport_immediate(viewport_id, builder, |ui, _class| {
            let ov_ctx = ui.ctx().clone();

            if self.last_passthrough != Some(is_locked) {
                ov_ctx.send_viewport_cmd(ViewportCommand::MousePassthrough(is_locked));
                self.last_passthrough = Some(is_locked);
            }

            // Work around winit adding WS_EX_LAYERED on MousePassthrough(true)
            // without calling SetLayeredWindowAttributes (which leaves alpha=0).
            if is_locked {
                ensure_overlay_layered_alpha();
            }

            let target_size = [win_size.x, win_size.y];
            if self.last_size != Some(target_size) {
                ov_ctx.send_viewport_cmd(ViewportCommand::InnerSize(win_size));
                self.last_size = Some(target_size);
            }

            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(Color32::TRANSPARENT))
                .show(ui, |ui| {
                    let rect = ui.max_rect();
                    let pill_rect = rect.shrink(1.5);
                    let rounding = CornerRadius::same(7);

                    if bg_alpha > 0 {
                        let fill = if highlight_active {
                            Color32::from_rgba_unmultiplied(
                                10u8.saturating_add(accent.r() / 10),
                                10u8.saturating_add(accent.g() / 10),
                                12u8.saturating_add(accent.b() / 10),
                                bg_alpha,
                            )
                        } else {
                            Color32::from_rgba_unmultiplied(10, 10, 12, bg_alpha)
                        };
                        ui.painter().rect_filled(pill_rect, rounding, fill);
                    }

                    if !is_locked {
                        let outline_rect = rect.shrink(1.0);
                        let tl = outline_rect.left_top();
                        let tr = outline_rect.right_top();
                        let br = outline_rect.right_bottom();
                        let bl = outline_rect.left_bottom();
                        let dashed = Shape::dashed_line(
                            &[tl, tr, br, bl, tl],
                            Stroke::new(1.0, Color32::from_rgba_unmultiplied(245, 245, 248, 220)),
                            5.0,
                            3.5,
                        );
                        ui.painter().extend(dashed);
                    } else if show_border || highlight_active {
                        let border_color = if highlight_active {
                            accent.gamma_multiply(0.85)
                        } else {
                            Color32::from_rgba_premultiplied(255, 255, 255, 28)
                        };
                        ui.painter().rect_stroke(
                            pill_rect,
                            rounding,
                            Stroke::new(1.0, border_color),
                            StrokeKind::Inside,
                        );
                    }

                    ui.painter().galley(
                        pill_rect.center() - galley.size() * 0.5,
                        std::sync::Arc::clone(&galley),
                        text_color,
                    );

                    if !is_locked {
                        let drag_resp = ui.interact(
                            rect,
                            ui.scope_id().with("overlay_drag"),
                            Sense::click_and_drag(),
                        );
                        if drag_resp.is_pointer_button_down_on() {
                            ov_ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                        }

                        if self.settled_frames < 3 {
                            self.settled_frames += 1;
                        } else if let Some(outer) = ov_ctx.input(|i| i.viewport().outer_rect) {
                            if (outer.min.x - cfg.pos[0]).abs() > 0.5
                                || (outer.min.y - cfg.pos[1]).abs() > 0.5
                            {
                                cfg.pos = [outer.min.x.max(0.0), outer.min.y.max(0.0)];
                                changed = true;
                            }
                        }
                    } else {
                        self.settled_frames = 0;
                    }

                    if ov_ctx.input(|i| i.viewport().close_requested()) {
                        cfg.enabled = false;
                        changed = true;
                    }
                });

            ov_ctx.request_repaint_after(refresh);
        });

        OverlayUpdate {
            changed,
            next_repaint: Some(refresh),
        }
    }
}

fn ensure_overlay_layered_alpha() {
    use windows::core::w;
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetLayeredWindowAttributes, GetWindowLongW, GetWindowThreadProcessId,
        SetLayeredWindowAttributes, GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
        WS_EX_LAYERED,
    };

    unsafe {
        let Ok(hwnd) = FindWindowW(None, w!("MesClicker Overlay")) else {
            return;
        };

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != std::process::id() {
            return;
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_LAYERED.0) != 0 {
            let mut alpha = 0u8;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
            let needs_fix = GetLayeredWindowAttributes(
                hwnd,
                None,
                Some(&mut alpha),
                Some(&mut flags),
            )
            .is_err()
                || (flags.0 & LWA_ALPHA.0) == 0
                || alpha != 255;

            if needs_fix {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            }
        }
    }
}
