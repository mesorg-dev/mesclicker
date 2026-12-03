//! Native Win32 layered, click-through, resizable CPS overlay with photo & GIF background.
//!
//! Uses a dedicated `WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//! popup window rendered via `UpdateLayeredWindow` (`ULW_ALPHA`), completely avoiding
//! `winit`'s `WS_EX_LAYERED` + OpenGL composition conflict on Windows.

use std::collections::HashSet;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};
use std::time::Duration;

use eframe::egui::{self, Color32, ColorImage, FontId, Vec2};
use windows::core::w;
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, GetWindowLongW,
    GetWindowRect, LoadCursorW, RegisterClassExW, SetWindowLongPtrW, SetWindowLongW,
    SetWindowPos, ShowWindow, UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA,
    GWL_EXSTYLE, HTBOTTOM, HTBOTTOMRIGHT, HTCAPTION, HTRIGHT, HTTRANSPARENT, HWND_TOPMOST,
    IDC_ARROW, MA_NOACTIVATE, MINMAXINFO, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_EXITSIZEMOVE,
    WM_GETMINMAXINFO, WM_MOUSEACTIVATE, WM_MOVE, WM_NCHITTEST, WM_NCDESTROY, WM_SIZE,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP, WM_ENTERSIZEMOVE,
};

use crate::background::BackgroundManager;
use crate::config::OverlayConfig;
use crate::cps::CpsReading;

const OVERLAY_CLASS_NAME: windows::core::PCWSTR = w!("MesClickerLayeredOverlayClass");
const OVERLAY_TITLE: windows::core::PCWSTR = w!("MesClicker Overlay");
static REGISTER_CLASS: Once = Once::new();

#[derive(Debug, Default)]
pub struct OverlayUpdate {
    pub changed: bool,
    pub next_repaint: Option<Duration>,
}

struct OverlayShared {
    locked: AtomicBool,
    rect_dirty: AtomicBool,
    resized_by_user: AtomicBool,
    in_size_move: AtomicBool,
    rect: Mutex<[i32; 4]>, // x, y, w, h in physical pixels
    min_phys: Mutex<[i32; 2]>,
    max_phys: Mutex<[i32; 2]>,
    repaint_ctx: egui::Context,
}

struct DibSurface {
    hdc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl DibSurface {
    fn ensure(&mut self, width: i32, height: i32) -> bool {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height && !self.bits.is_null() {
            return true;
        }
        self.destroy();

        unsafe {
            let screen_dc = GetDC(None);
            let hdc = CreateCompatibleDC(Some(screen_dc));
            let _ = ReleaseDC(None, screen_dc);
            if hdc.0.is_null() {
                return false;
            }

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };

            let mut raw_bits: *mut c_void = std::ptr::null_mut();
            let Ok(bitmap) =
                CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut raw_bits, None, 0)
            else {
                let _ = DeleteDC(hdc);
                return false;
            };
            if raw_bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(hdc);
                return false;
            }

            let old_obj = SelectObject(hdc, bitmap.into());
            self.hdc = hdc;
            self.bitmap = bitmap;
            self.old_obj = old_obj;
            self.bits = raw_bits.cast::<u8>();
            self.width = width;
            self.height = height;
            true
        }
    }

    fn pixels_mut(&mut self) -> Option<&mut [u8]> {
        if self.bits.is_null() || self.width <= 0 || self.height <= 0 {
            return None;
        }
        let len = (self.width as usize) * (self.height as usize) * 4;
        Some(unsafe { std::slice::from_raw_parts_mut(self.bits, len) })
    }

    fn destroy(&mut self) {
        unsafe {
            if !self.hdc.0.is_null() {
                if !self.old_obj.0.is_null() {
                    SelectObject(self.hdc, self.old_obj);
                    self.old_obj = HGDIOBJ::default();
                }
                if !self.bitmap.0.is_null() {
                    let _ = DeleteObject(self.bitmap.into());
                    self.bitmap = HBITMAP::default();
                }
                let _ = DeleteDC(self.hdc);
                self.hdc = HDC::default();
            }
            self.bits = std::ptr::null_mut();
            self.width = 0;
            self.height = 0;
        }
    }
}

impl Default for DibSurface {
    fn default() -> Self {
        Self {
            hdc: HDC::default(),
            bitmap: HBITMAP::default(),
            old_obj: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            width: 0,
            height: 0,
        }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[derive(PartialEq)]
struct RenderKey {
    text: String,
    accent: Color32,
    text_color: [u8; 3],
    font_size_tenths: i32,
    bg_opacity_pct: i32,
    opacity_pct: i32,
    dimming_pct: i32,
    show_border: bool,
    highlight_active: bool,
    locked: bool,
    phys_w: i32,
    phys_h: i32,
    bg_key: Option<u64>,
    ppp_pct: i32,
}

pub struct OverlayState {
    hwnd: HWND,
    shared: Option<Box<OverlayShared>>,
    dib: DibSurface,
    visible: bool,
    last_locked: Option<bool>,
    last_pos: Option<[i32; 2]>,
    last_render_key: Option<RenderKey>,
    font_atlas: Option<ColorImage>,
    cached_glyph_keys: HashSet<(char, u32)>,
    pub background: BackgroundManager,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            hwnd: HWND::default(),
            shared: None,
            dib: DibSurface::default(),
            visible: false,
            last_locked: None,
            last_pos: None,
            last_render_key: None,
            font_atlas: None,
            cached_glyph_keys: HashSet::new(),
            background: BackgroundManager::new("overlay", (800, 400), (600, 300)),
        }
    }
}

impl Drop for OverlayState {
    fn drop(&mut self) {
        self.destroy();
    }
}

impl OverlayState {
    pub fn sync_from_config(&mut self, cfg: &OverlayConfig, ctx: &egui::Context) {
        self.background
            .sync_initial(cfg.background_path.as_deref(), ctx);
    }

    pub fn load_background(&mut self, path: impl AsRef<Path>, ctx: &egui::Context) {
        self.background.load(path.as_ref().to_path_buf(), ctx);
    }

    pub fn clear_background(&mut self) {
        self.background.clear();
    }

    pub fn destroy(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND::default();
        }
        self.shared = None;
        self.visible = false;
        self.last_locked = None;
        self.last_pos = None;
        self.last_render_key = None;
        self.dib.destroy();
    }

    fn ensure_window(&mut self, cfg: &OverlayConfig, ctx: &egui::Context, ppp: f32) -> bool {
        if !self.hwnd.0.is_null() {
            return true;
        }

        register_overlay_class();

        let shared = Box::new(OverlayShared {
            locked: AtomicBool::new(cfg.locked),
            rect_dirty: AtomicBool::new(false),
            resized_by_user: AtomicBool::new(false),
            in_size_move: AtomicBool::new(false),
            rect: Mutex::new([
                (cfg.pos[0] * ppp).round() as i32,
                (cfg.pos[1] * ppp).round() as i32,
                (cfg.width * ppp).round() as i32,
                (cfg.height * ppp).round() as i32,
            ]),
            min_phys: Mutex::new([
                (60.0 * ppp).round() as i32,
                (24.0 * ppp).round() as i32,
            ]),
            max_phys: Mutex::new([
                (800.0 * ppp).round() as i32,
                (400.0 * ppp).round() as i32,
            ]),
            repaint_ctx: ctx.clone(),
        });

        let ex_style = WS_EX_LAYERED
            | WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | if cfg.locked {
                WS_EX_TRANSPARENT
            } else {
                Default::default()
            };

        let module = unsafe { GetModuleHandleW(None) }.ok();
        let instance = module.map(|h| HINSTANCE(h.0));

        let x = (cfg.pos[0] * ppp).round() as i32;
        let y = (cfg.pos[1] * ppp).round() as i32;
        let w = (cfg.width * ppp).round().max(60.0) as i32;
        let h = (cfg.height * ppp).round().max(24.0) as i32;

        let shared_ptr = (&*shared) as *const OverlayShared as isize;
        let Ok(hwnd) = (unsafe {
            CreateWindowExW(
                ex_style,
                OVERLAY_CLASS_NAME,
                OVERLAY_TITLE,
                WS_POPUP,
                x,
                y,
                w,
                h,
                None,
                None,
                instance,
                None,
            )
        }) else {
            return false;
        };

        unsafe {
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared_ptr);
        }
        self.hwnd = hwnd;
        self.shared = Some(shared);
        self.last_locked = Some(cfg.locked);
        self.last_pos = Some([x, y]);
        true
    }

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
            if self.visible && !self.hwnd.0.is_null() {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                self.visible = false;
                self.last_render_key = None;
            }
            return OverlayUpdate {
                changed: false,
                next_repaint: None,
            };
        }

        self.background
            .sync_initial(cfg.background_path.as_deref(), ctx);

        let ppp = ctx.pixels_per_point().max(1.0);
        if !self.ensure_window(cfg, ctx, ppp) {
            return OverlayUpdate::default();
        }

        let mut changed = false;

        // Pull back position / size changes made by the user dragging or resizing while unlocked.
        if let Some(shared) = &self.shared {
            shared.locked.store(cfg.locked, Ordering::Release);
            if let Ok(mut min_p) = shared.min_phys.lock() {
                *min_p = [(60.0 * ppp).round() as i32, (24.0 * ppp).round() as i32];
            }
            if let Ok(mut max_p) = shared.max_phys.lock() {
                *max_p = [(800.0 * ppp).round() as i32, (400.0 * ppp).round() as i32];
            }

            if shared.rect_dirty.swap(false, Ordering::AcqRel) {
                if let Ok(r) = shared.rect.lock() {
                    let new_x = (r[0] as f32 / ppp).max(0.0);
                    let new_y = (r[1] as f32 / ppp).max(0.0);
                    if (new_x - cfg.pos[0]).abs() > 0.5 || (new_y - cfg.pos[1]).abs() > 0.5 {
                        cfg.pos = [new_x, new_y];
                        self.last_pos = Some([r[0], r[1]]);
                        changed = true;
                    }
                    if shared.resized_by_user.swap(false, Ordering::AcqRel) {
                        let new_w = (r[2] as f32 / ppp).clamp(60.0, 800.0);
                        let new_h = (r[3] as f32 / ppp).clamp(24.0, 400.0);
                        cfg.auto_size = false;
                        if (new_w - cfg.width).abs() > 0.5 || (new_h - cfg.height).abs() > 0.5 {
                            cfg.width = new_w;
                            cfg.height = new_h;
                            changed = true;
                        }
                    }
                }
            }
        }

        // Update click-through ex-style if lock state changed.
        if self.last_locked != Some(cfg.locked) {
            unsafe {
                let mut ex = GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32;
                if cfg.locked {
                    ex |= WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;
                } else {
                    ex &= !WS_EX_TRANSPARENT.0;
                    ex |= WS_EX_LAYERED.0;
                }
                let _ = SetWindowLongW(self.hwnd, GWL_EXSTYLE, ex as i32);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            self.last_locked = Some(cfg.locked);
        }

        let text = cfg.format_text(reading.left, reading.right);
        let text_color = if cfg.highlight_on_active && engine_active {
            accent
        } else {
            Color32::from_rgb(cfg.text_color[0], cfg.text_color[1], cfg.text_color[2])
        };

        // Ensure font atlas has all characters at this font size.
        let font_key = (cfg.font_size * 10.0).round() as u32;
        let mut need_atlas = self.font_atlas.is_none();
        for ch in text.chars() {
            if self.cached_glyph_keys.insert((ch, font_key)) {
                need_atlas = true;
            }
        }

        let galley = ctx.fonts_mut(|fonts| {
            let g = fonts.layout_no_wrap(text.clone(), FontId::proportional(cfg.font_size), text_color);
            if need_atlas || self.font_atlas.as_ref().is_some_and(|a| a.size != fonts.font_image_size()) {
                self.font_atlas = Some(fonts.image());
            }
            g
        });

        let auto_logical = (galley.size() + Vec2::new(18.0, 10.0))
            .ceil()
            .max(Vec2::new(60.0, 26.0));
        let logical_size = if cfg.auto_size {
            auto_logical
        } else {
            Vec2::new(cfg.width.clamp(60.0, 800.0), cfg.height.clamp(24.0, 400.0))
        };

        let phys_w = (logical_size.x * ppp).round().max(1.0) as i32;
        let phys_h = (logical_size.y * ppp).round().max(1.0) as i32;

        let is_sizing_now = self
            .shared
            .as_ref()
            .is_some_and(|s| s.in_size_move.load(Ordering::Acquire));

        let pos_x = (cfg.pos[0] * ppp).round() as i32;
        let pos_y = (cfg.pos[1] * ppp).round() as i32;

        // Fetch current background photo/GIF frame (if configured).
        let bg_frame = self.background.advance_and_get_image(ctx);
        let (bg_img_opt, bg_key, bg_repaint) = match &bg_frame {
            Some((img, key, delay)) => (Some(img.as_ref()), Some(*key), *delay),
            None => (None, None, None),
        };

        let highlight_active = cfg.highlight_on_active && engine_active;
        let key = RenderKey {
            text,
            accent: if highlight_active {
                accent
            } else {
                Color32::TRANSPARENT
            },
            text_color: cfg.text_color,
            font_size_tenths: (cfg.font_size * 10.0).round() as i32,
            bg_opacity_pct: (cfg.bg_opacity * 100.0).round() as i32,
            opacity_pct: (cfg.opacity * 100.0).round() as i32,
            dimming_pct: (cfg.background_dimming * 100.0).round() as i32,
            show_border: cfg.show_border,
            highlight_active,
            locked: cfg.locked,
            phys_w,
            phys_h,
            bg_key,
            ppp_pct: (ppp * 100.0).round() as i32,
        };

        let pos_changed = self.last_pos != Some([pos_x, pos_y]) && !is_sizing_now;
        let needs_redraw = self.last_render_key.as_ref() != Some(&key) || !self.visible;

        if (needs_redraw || pos_changed) && self.dib.ensure(phys_w, phys_h) {
            if needs_redraw {
                render_overlay_pixels(
                    &mut self.dib,
                    cfg,
                    accent,
                    highlight_active,
                    &galley,
                    self.font_atlas.as_ref(),
                    bg_img_opt,
                    ppp,
                );
                self.last_render_key = Some(key);
            }

            let pt_dst = POINT { x: pos_x, y: pos_y };
            let size = SIZE {
                cx: phys_w,
                cy: phys_h,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };

            unsafe {
                let _ = UpdateLayeredWindow(
                    self.hwnd,
                    None,
                    if is_sizing_now { None } else { Some(&pt_dst) },
                    Some(&size),
                    Some(self.dib.hdc),
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );

                if !self.visible {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    self.visible = true;
                }
            }
            self.last_pos = Some([pos_x, pos_y]);
        }

        let mut refresh = if engine_active || reading.total() > 0.0 || !cfg.locked {
            Duration::from_millis(33) // ~30 Hz live CPS refresh
        } else {
            Duration::from_millis(400)
        };
        if let Some(gif_delay) = bg_repaint {
            refresh = refresh.min(gif_delay);
        }

        OverlayUpdate {
            changed,
            next_repaint: Some(refresh),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_overlay_pixels(
    dib: &mut DibSurface,
    cfg: &OverlayConfig,
    accent: Color32,
    highlight_active: bool,
    galley: &eframe::egui::Galley,
    font_atlas: Option<&ColorImage>,
    bg_image: Option<&ColorImage>,
    ppp: f32,
) {
    let w = dib.width;
    let h = dib.height;
    let Some(pixels) = dib.pixels_mut() else {
        return;
    };

    let overall_a = cfg.opacity.clamp(0.10, 1.0);
    let bg_a = cfg.bg_opacity.clamp(0.0, 1.0) * overall_a;
    let dimming = cfg.background_dimming.clamp(0.0, 0.95);

    let pad = 1.5 * ppp;
    let left = pad;
    let top = pad;
    let right = (w as f32) - pad;
    let bottom = (h as f32) - pad;
    let pill_w = (right - left).max(1.0);
    let pill_h = (bottom - top).max(1.0);
    let cx = (left + right) * 0.5;
    let cy = (top + bottom) * 0.5;
    let half_w = pill_w * 0.5;
    let half_h = pill_h * 0.5;
    let radius = (7.0 * ppp).min(half_w).min(half_h);

    let base_fill = if highlight_active {
        [
            10.0 + (accent.r() as f32) * 0.10,
            10.0 + (accent.g() as f32) * 0.10,
            12.0 + (accent.b() as f32) * 0.10,
        ]
    } else {
        [10.0, 10.0, 12.0]
    };

    let (border_rgb, border_a) = if !cfg.locked {
        ([245.0, 245.0, 248.0], 0.85 * overall_a)
    } else if highlight_active {
        (
            [accent.r() as f32, accent.g() as f32, accent.b() as f32],
            0.85 * overall_a,
        )
    } else if cfg.show_border {
        ([255.0, 255.0, 255.0], 0.16 * overall_a)
    } else {
        ([0.0, 0.0, 0.0], 0.0)
    };

    let uv_rect = bg_image.map(|img| {
        crate::background::cover_uv(
            Vec2::new(img.size[0] as f32, img.size[1] as f32),
            Vec2::new(pill_w, pill_h),
        )
    });

    // 1. Background + rounded pill SDF + border
    for py in 0..h {
        let fy = py as f32 + 0.5;
        let dy = (fy - cy).abs() - (half_h - radius);
        let v_norm = ((fy - top) / pill_h).clamp(0.0, 1.0);

        for px in 0..w {
            let fx = px as f32 + 0.5;
            let dx = (fx - cx).abs() - (half_w - radius);

            let qx = dx.max(0.0);
            let qy = dy.max(0.0);
            let sd = (qx * qx + qy * qy).sqrt() + dx.max(dy).min(0.0) - radius;

            let idx = ((py * w + px) * 4) as usize;

            // Outside the outer border edge
            if sd > 0.75 {
                pixels[idx] = 0;
                pixels[idx + 1] = 0;
                pixels[idx + 2] = 0;
                pixels[idx + 3] = 0;
                continue;
            }

            let fill_cov = (0.5 - sd).clamp(0.0, 1.0);

            let (mut r, mut g, mut b, mut a) = if let (Some(img), Some(uv)) = (bg_image, uv_rect) {
                let u_norm = ((fx - left) / pill_w).clamp(0.0, 1.0);
                let u = uv.min.x + u_norm * (uv.max.x - uv.min.x);
                let v = uv.min.y + v_norm * (uv.max.y - uv.min.y);
                let [ir, ig, ib, ia] = sample_image_bilinear(img, u, v);
                let shade = 1.0 - dimming;
                let alpha = (ia as f32 / 255.0) * bg_a * fill_cov;
                ((ir as f32) * shade, (ig as f32) * shade, (ib as f32) * shade, alpha)
            } else {
                (base_fill[0], base_fill[1], base_fill[2], bg_a * fill_cov)
            };

            // Premultiply fill
            let mut pr = r * a;
            let mut pg = g * a;
            let mut pb = b * a;
            let mut pa = a;

            // Stroke border (~1.1 px inside outer edge)
            if border_a > 0.0 && sd >= -(1.15 * ppp) {
                let stroke_cov = if !cfg.locked {
                    // Subtle dashed pattern when unlocked
                    let perim_phase = ((px + py) as f32 / (4.0 * ppp)) as i32;
                    if perim_phase % 2 == 0 {
                        (0.75 - sd).clamp(0.0, 1.0) * ((sd + 1.25 * ppp).clamp(0.0, 1.0))
                    } else {
                        0.0
                    }
                } else {
                    (0.75 - sd).clamp(0.0, 1.0) * ((sd + 1.2 * ppp).clamp(0.0, 1.0))
                };
                let sa = border_a * stroke_cov;
                if sa > 0.0 {
                    let inv = 1.0 - sa;
                    pr = border_rgb[0] * sa + pr * inv;
                    pg = border_rgb[1] * sa + pg * inv;
                    pb = border_rgb[2] * sa + pb * inv;
                    pa = sa + pa * inv;
                }
            }

            // Resize grip indicator in bottom-right corner when unlocked
            if !cfg.locked {
                let gx = (w - 1) - px;
                let gy = (h - 1) - py;
                if gx >= 3 && gx <= 11 && gy >= 3 && gy <= 11 && (gx + gy == 9 || gx + gy == 13) {
                    let ga = 0.85 * overall_a;
                    let inv = 1.0 - ga;
                    pr = 240.0 * ga + pr * inv;
                    pg = 242.0 * ga + pg * inv;
                    pb = 248.0 * ga + pb * inv;
                    pa = ga + pa * inv;
                }
            }

            let _ = (&mut r, &mut g, &mut b, &mut a);
            pixels[idx] = pb.clamp(0.0, 255.0).round() as u8;
            pixels[idx + 1] = pg.clamp(0.0, 255.0).round() as u8;
            pixels[idx + 2] = pr.clamp(0.0, 255.0).round() as u8;
            pixels[idx + 3] = (pa * 255.0).clamp(0.0, 255.0).round() as u8;
        }
    }

    // 2. Render text glyphs from egui's pre-tessellated Galley mesh + font atlas
    if let Some(atlas) = font_atlas {
        let origin_x = (w as f32) * 0.5 - (galley.size().x * ppp) * 0.5;
        let origin_y = (h as f32) * 0.5 - (galley.size().y * ppp) * 0.5;
        let atlas_w = atlas.size[0] as f32;
        let atlas_h = atlas.size[1] as f32;

        for placed_row in &galley.rows {
            let row_ox = origin_x + placed_row.pos.x * ppp;
            let row_oy = origin_y + placed_row.pos.y * ppp;

            for quad in placed_row.row.visuals.mesh.vertices.chunks_exact(4) {
                let min_x = quad[0].pos.x.min(quad[2].pos.x) * ppp + row_ox;
                let max_x = quad[0].pos.x.max(quad[2].pos.x) * ppp + row_ox;
                let min_y = quad[0].pos.y.min(quad[2].pos.y) * ppp + row_oy;
                let max_y = quad[0].pos.y.max(quad[2].pos.y) * ppp + row_oy;

                let u0 = quad[0].uv.x.min(quad[2].uv.x);
                let u1 = quad[0].uv.x.max(quad[2].uv.x);
                let v0 = quad[0].uv.y.min(quad[2].uv.y);
                let v1 = quad[0].uv.y.max(quad[2].uv.y);

                let [cr, cg, cb, ca] = quad[0].color.to_srgba_unmultiplied();
                let color_a = (ca as f32 / 255.0) * overall_a;
                if color_a <= 0.0 {
                    continue;
                }

                let x_start = (min_x.floor() as i32).max(2);
                let x_end = (max_x.ceil() as i32).min(w - 2);
                let y_start = (min_y.floor() as i32).max(2);
                let y_end = (max_y.ceil() as i32).min(h - 2);

                let span_x = (max_x - min_x).max(0.001);
                let span_y = (max_y - min_y).max(0.001);

                for py in y_start..y_end {
                    let ty = ((py as f32 + 0.5) - min_y) / span_y;
                    if !(0.0..=1.0).contains(&ty) {
                        continue;
                    }
                    let v = v0 + ty * (v1 - v0);
                    let ay = (v * atlas_h - 0.5).clamp(0.0, atlas_h - 1.0);
                    let ay0 = ay.floor() as usize;
                    let ay1 = (ay0 + 1).min(atlas.size[1].saturating_sub(1));
                    let fy = ay - ay0 as f32;

                    for px in x_start..x_end {
                        let tx = ((px as f32 + 0.5) - min_x) / span_x;
                        if !(0.0..=1.0).contains(&tx) {
                            continue;
                        }
                        let u = u0 + tx * (u1 - u0);
                        let ax = (u * atlas_w - 0.5).clamp(0.0, atlas_w - 1.0);
                        let ax0 = ax.floor() as usize;
                        let ax1 = (ax0 + 1).min(atlas.size[0].saturating_sub(1));
                        let fx = ax - ax0 as f32;

                        let c00 = atlas.pixels[ay0 * atlas.size[0] + ax0].a() as f32;
                        let c10 = atlas.pixels[ay0 * atlas.size[0] + ax1].a() as f32;
                        let c01 = atlas.pixels[ay1 * atlas.size[0] + ax0].a() as f32;
                        let c11 = atlas.pixels[ay1 * atlas.size[0] + ax1].a() as f32;

                        let top_a = c00 + (c10 - c00) * fx;
                        let bot_a = c01 + (c11 - c01) * fx;
                        let glyph_cov = (top_a + (bot_a - top_a) * fy) / 255.0;
                        let sa = glyph_cov * color_a;
                        if sa <= 0.002 {
                            continue;
                        }

                        let idx = ((py * w + px) * 4) as usize;
                        let dst_b = pixels[idx] as f32;
                        let dst_g = pixels[idx + 1] as f32;
                        let dst_r = pixels[idx + 2] as f32;
                        let dst_a = pixels[idx + 3] as f32 / 255.0;

                        let inv = 1.0 - sa;
                        let out_r = (cr as f32) * sa + dst_r * inv;
                        let out_g = (cg as f32) * sa + dst_g * inv;
                        let out_b = (cb as f32) * sa + dst_b * inv;
                        let out_a = sa + dst_a * inv;

                        pixels[idx] = out_b.clamp(0.0, 255.0).round() as u8;
                        pixels[idx + 1] = out_g.clamp(0.0, 255.0).round() as u8;
                        pixels[idx + 2] = out_r.clamp(0.0, 255.0).round() as u8;
                        pixels[idx + 3] = (out_a * 255.0).clamp(0.0, 255.0).round() as u8;
                    }
                }
            }
        }
    }
}

#[inline]
fn sample_image_bilinear(img: &ColorImage, u: f32, v: f32) -> [u8; 4] {
    let w = img.size[0];
    let h = img.size[1];
    if w == 0 || h == 0 {
        return [0, 0, 0, 0];
    }

    let x = (u * (w.saturating_sub(1) as f32)).clamp(0.0, (w - 1) as f32);
    let y = (v * (h.saturating_sub(1) as f32)).clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let p00 = img.pixels[y0 * w + x0].to_srgba_unmultiplied();
    let p10 = img.pixels[y0 * w + x1].to_srgba_unmultiplied();
    let p01 = img.pixels[y1 * w + x0].to_srgba_unmultiplied();
    let p11 = img.pixels[y1 * w + x1].to_srgba_unmultiplied();

    let mut out = [0u8; 4];
    for c in 0..4 {
        let t = p00[c] as f32 + (p10[c] as f32 - p00[c] as f32) * fx;
        let b = p01[c] as f32 + (p11[c] as f32 - p01[c] as f32) * fx;
        out[c] = (t + (b - t) * fy).clamp(0.0, 255.0).round() as u8;
    }
    out
}

fn register_overlay_class() {
    REGISTER_CLASS.call_once(|| unsafe {
        let module = GetModuleHandleW(None).ok();
        let instance = module.map(|h| HINSTANCE(h.0)).unwrap_or_default();
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: instance,
            hCursor: cursor,
            lpszClassName: OVERLAY_CLASS_NAME,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    });
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const OverlayShared;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let shared = unsafe { &*ptr };

    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            if shared.locked.load(Ordering::Acquire) {
                return LRESULT(HTTRANSPARENT as isize);
            }
            let screen_x = (lparam.0 & 0xFFFF) as i16 as i32;
            let screen_y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut wr) }.is_ok() {
                let lx = screen_x - wr.left;
                let ly = screen_y - wr.top;
                let w = wr.right - wr.left;
                let h = wr.bottom - wr.top;
                if lx >= w - 12 && ly >= h - 12 {
                    return LRESULT(HTBOTTOMRIGHT as isize);
                }
                if lx >= w - 6 {
                    return LRESULT(HTRIGHT as isize);
                }
                if ly >= h - 6 {
                    return LRESULT(HTBOTTOM as isize);
                }
            }
            LRESULT(HTCAPTION as isize)
        }
        WM_GETMINMAXINFO => {
            let mmi = lparam.0 as *mut MINMAXINFO;
            if !mmi.is_null() {
                if let Ok(min_p) = shared.min_phys.lock() {
                    unsafe {
                        (*mmi).ptMinTrackSize.x = min_p[0];
                        (*mmi).ptMinTrackSize.y = min_p[1];
                    }
                }
                if let Ok(max_p) = shared.max_phys.lock() {
                    unsafe {
                        (*mmi).ptMaxTrackSize.x = max_p[0];
                        (*mmi).ptMaxTrackSize.y = max_p[1];
                    }
                }
            }
            LRESULT(0)
        }
        WM_ENTERSIZEMOVE => {
            shared.in_size_move.store(true, Ordering::Release);
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            shared.in_size_move.store(false, Ordering::Release);
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut wr) }.is_ok() {
                if let Ok(mut r) = shared.rect.lock() {
                    let old_w = r[2];
                    let old_h = r[3];
                    let new_w = wr.right - wr.left;
                    let new_h = wr.bottom - wr.top;
                    *r = [wr.left, wr.top, new_w, new_h];
                    if (new_w - old_w).abs() > 1 || (new_h - old_h).abs() > 1 {
                        shared.resized_by_user.store(true, Ordering::Release);
                    }
                    shared.rect_dirty.store(true, Ordering::Release);
                }
            }
            shared.repaint_ctx.request_repaint();
            LRESULT(0)
        }
        WM_MOVE => {
            if shared.in_size_move.load(Ordering::Acquire) {
                let mut wr = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut wr) }.is_ok() {
                    if let Ok(mut r) = shared.rect.lock() {
                        r[0] = wr.left;
                        r[1] = wr.top;
                        shared.rect_dirty.store(true, Ordering::Release);
                    }
                }
            }
            LRESULT(0)
        }
        WM_SIZE => {
            if shared.in_size_move.load(Ordering::Acquire) {
                let new_w = (lparam.0 & 0xFFFF) as u16 as i32;
                let new_h = ((lparam.0 >> 16) & 0xFFFF) as u16 as i32;
                if new_w > 0 && new_h > 0 {
                    if let Ok(mut r) = shared.rect.lock() {
                        if r[2] != new_w || r[3] != new_h {
                            r[2] = new_w;
                            r[3] = new_h;
                            shared.resized_by_user.store(true, Ordering::Release);
                            shared.rect_dirty.store(true, Ordering::Release);
                        }
                    }
                    shared.repaint_ctx.request_repaint();
                }
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            unsafe {
                let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
