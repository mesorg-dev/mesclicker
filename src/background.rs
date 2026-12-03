//! Background image and animated GIF loader with zero idle-repaint overhead.
//!
//! Images and GIF frames are decoded and downscaled once on a worker thread so
//! large files do not bloat memory or stall the UI thread. Static backgrounds
//! never request periodic repaints; animated GIFs schedule repaints strictly on
//! each frame's original delay.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, Pos2, Rect, Shape, TextureHandle, TextureId,
    TextureOptions, Vec2,
};
use eframe::epaint::RectShape;
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, Delay, ImageFormat, ImageReader, RgbaImage};

const MAX_ASPECT_SIDE: u32 = 1280;
const MAX_GIF_FRAMES: usize = 300;

struct GifFrame {
    delay: Duration,
    image: Arc<ColorImage>,
    texture: Option<TextureHandle>,
}

enum LoadedPayload {
    Static(Arc<ColorImage>),
    Animated(Vec<(Arc<ColorImage>, Duration)>),
}

struct LoadMessage {
    generation: u64,
    result: Result<LoadedPayload, String>,
}

enum ActiveBackground {
    None,
    Loading,
    Static {
        image: Arc<ColorImage>,
        texture: Option<TextureHandle>,
    },
    Animated {
        frames: Vec<GifFrame>,
        index: usize,
        next_switch: Instant,
    },
}

pub struct BackgroundManager {
    id_prefix: &'static str,
    static_target: (u32, u32),
    gif_target: (u32, u32),
    generation: u64,
    active: ActiveBackground,
    loaded_path: Option<PathBuf>,
    last_error: Option<String>,
    pending_rx: Option<Receiver<LoadMessage>>,
}

impl Default for BackgroundManager {
    fn default() -> Self {
        Self::new("main", (1080, 900), (540, 620))
    }
}

impl BackgroundManager {
    pub fn new(id_prefix: &'static str, static_target: (u32, u32), gif_target: (u32, u32)) -> Self {
        Self {
            id_prefix,
            static_target,
            gif_target,
            generation: 0,
            active: ActiveBackground::None,
            loaded_path: None,
            last_error: None,
            pending_rx: None,
        }
    }

    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.active = ActiveBackground::None;
        self.loaded_path = None;
        self.last_error = None;
        self.pending_rx = None;
    }

    pub fn load(&mut self, path: PathBuf, ctx: &egui::Context) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;

        self.active = ActiveBackground::Loading;
        self.loaded_path = Some(path.clone());
        self.last_error = None;

        let (tx, rx) = mpsc::channel();
        self.pending_rx = Some(rx);

        let static_target = self.static_target;
        let gif_target = self.gif_target;
        let repaint_ctx = ctx.clone();
        if let Err(err) = thread::Builder::new()
            .name(format!("mesclicker-bg-{}", self.id_prefix))
            .spawn(move || {
                let result = decode_background(&path, static_target, gif_target);
                let _ = tx.send(LoadMessage { generation, result });
                repaint_ctx.request_repaint();
            })
        {
            self.active = ActiveBackground::None;
            self.pending_rx = None;
            self.last_error = Some(format!("Failed to start background loader: {err}"));
        }
    }

    pub fn sync_initial(&mut self, configured_path: Option<&Path>, ctx: &egui::Context) {
        if self.loaded_path.as_deref() == configured_path {
            return;
        }
        match configured_path {
            Some(path) => self.load(path.to_path_buf(), ctx),
            None => self.clear(),
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.active, ActiveBackground::Loading)
    }

    pub fn is_animated(&self) -> bool {
        matches!(self.active, ActiveBackground::Animated { .. })
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn frame_count(&self) -> usize {
        match &self.active {
            ActiveBackground::Static { .. } => 1,
            ActiveBackground::Animated { frames, .. } => frames.len(),
            _ => 0,
        }
    }

    /// Polls worker completion and advances animated GIF playback if needed,
    /// returning `(current_image, generation_plus_frame_key, next_repaint_delay)`.
    pub fn advance_and_get_image(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<(Arc<ColorImage>, u64, Option<Duration>)> {
        self.poll_worker(ctx);

        let now = Instant::now();
        match &mut self.active {
            ActiveBackground::None | ActiveBackground::Loading => None,
            ActiveBackground::Static { image, .. } => {
                Some((Arc::clone(image), self.generation << 16, None))
            }
            ActiveBackground::Animated {
                frames,
                index,
                next_switch,
            } => {
                if frames.is_empty() {
                    return None;
                }
                if now >= *next_switch {
                    *index = (*index + 1) % frames.len();
                    *next_switch = now + frames[*index].delay;
                }
                let delay = next_switch.saturating_duration_since(now);
                let next_repaint = Some(delay.max(Duration::from_millis(16)));
                let key = (self.generation << 16) | (*index as u64);
                Some((Arc::clone(&frames[*index].image), key, next_repaint))
            }
        }
    }

    /// Returns a GPU texture handle for the current frame and optional next GIF repaint delay.
    pub fn current_texture(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<(TextureId, Vec2, Option<Duration>)> {
        self.poll_worker(ctx);

        let now = Instant::now();
        let prefix = self.id_prefix;
        let gen_id = self.generation;

        match &mut self.active {
            ActiveBackground::None | ActiveBackground::Loading => None,
            ActiveBackground::Static { image, texture } => {
                let handle = texture.get_or_insert_with(|| {
                    ctx.load_texture(
                        format!("mesclicker-bg-{prefix}-static-{gen_id}"),
                        image.as_ref().clone(),
                        TextureOptions::LINEAR,
                    )
                });
                Some((handle.id(), handle.size_vec2(), None))
            }
            ActiveBackground::Animated {
                frames,
                index,
                next_switch,
            } => {
                if frames.is_empty() {
                    return None;
                }
                if now >= *next_switch {
                    *index = (*index + 1) % frames.len();
                    *next_switch = now + frames[*index].delay;
                }
                let delay = next_switch.saturating_duration_since(now);
                let next_repaint = Some(delay.max(Duration::from_millis(16)));
                let current_index = *index;
                let slot = &mut frames[current_index];
                let handle = slot.texture.get_or_insert_with(|| {
                    ctx.load_texture(
                        format!("mesclicker-bg-{prefix}-gif-{gen_id}-{current_index}"),
                        slot.image.as_ref().clone(),
                        TextureOptions::LINEAR,
                    )
                });
                Some((handle.id(), handle.size_vec2(), next_repaint))
            }
        }
    }

    /// Polls any finished decode, advances GIF playback by frame delay, paints
    /// the cover-fitted background + dimming scrim, and schedules the next GIF
    /// frame repaint only when animated.
    pub fn update_and_paint(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        rect: Rect,
        dimming: f32,
    ) {
        self.paint_rounded(ctx, painter, rect, CornerRadius::ZERO, dimming, 1.0);
    }

    /// Paints the current background image/GIF cover-fitted inside `rect` with
    /// rounded corners, opacity tint, and a dimming scrim.
    pub fn paint_rounded(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        rect: Rect,
        rounding: CornerRadius,
        dimming: f32,
        opacity: f32,
    ) -> bool {
        let Some((texture_id, size, next_repaint)) = self.current_texture(ctx) else {
            return false;
        };

        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        if alpha > 0 {
            let uv = cover_uv(size, rect.size());
            let tint = Color32::from_white_alpha(alpha);
            if rounding == CornerRadius::ZERO {
                painter.image(texture_id, rect, uv, tint);
            } else {
                painter.add(Shape::Rect(
                    RectShape::filled(rect, rounding, tint).with_texture(texture_id, uv),
                ));
            }

            let scrim_alpha =
                (dimming.clamp(0.0, 0.95) * opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
            if scrim_alpha > 0 {
                painter.rect_filled(rect, rounding, Color32::from_black_alpha(scrim_alpha));
            }
        }

        if let Some(delay) = next_repaint {
            ctx.request_repaint_after(delay);
        }

        true
    }

    fn poll_worker(&mut self, _ctx: &egui::Context) {
        let Some(rx) = &self.pending_rx else {
            return;
        };

        let Ok(msg) = rx.try_recv() else {
            return;
        };

        self.pending_rx = None;
        if msg.generation != self.generation {
            return;
        }

        match msg.result {
            Ok(LoadedPayload::Static(image)) => {
                self.active = ActiveBackground::Static {
                    image,
                    texture: None,
                };
                self.last_error = None;
            }
            Ok(LoadedPayload::Animated(raw_frames)) => {
                if raw_frames.is_empty() {
                    self.active = ActiveBackground::None;
                    self.last_error = Some("GIF has no frames".to_owned());
                    return;
                }

                let first_delay = raw_frames[0].1;
                let frames = raw_frames
                    .into_iter()
                    .map(|(image, delay)| GifFrame {
                        delay,
                        image,
                        texture: None,
                    })
                    .collect();

                self.active = ActiveBackground::Animated {
                    frames,
                    index: 0,
                    next_switch: Instant::now() + first_delay,
                };
                self.last_error = None;
            }
            Err(err) => {
                self.active = ActiveBackground::None;
                self.last_error = Some(err);
            }
        }
    }
}

fn decode_background(
    path: &Path,
    static_target: (u32, u32),
    gif_target: (u32, u32),
) -> Result<LoadedPayload, String> {
    let reader = ImageReader::open(path)
        .map_err(|err| format!("Failed to open file: {err}"))?
        .with_guessed_format()
        .map_err(|err| format!("Failed to detect format: {err}"))?;

    if reader.format() == Some(ImageFormat::Gif) {
        let file = File::open(path).map_err(|err| format!("Failed to open GIF: {err}"))?;
        let decoder = GifDecoder::new(BufReader::new(file))
            .map_err(|err| format!("Failed to decode GIF: {err}"))?;

        let mut decoded = Vec::new();
        for frame_res in decoder.into_frames().take(MAX_GIF_FRAMES) {
            let frame = frame_res.map_err(|err| format!("Failed to read GIF frame: {err}"))?;
            let delay = frame_delay(frame.delay());
            let rgba = downscale_cover(frame.into_buffer(), gif_target.0, gif_target.1);
            let color_image = Arc::new(rgba_to_color_image(rgba));
            decoded.push((color_image, delay));
        }

        if decoded.len() <= 1 {
            let single = decoded
                .into_iter()
                .next()
                .map(|(img, _)| img)
                .ok_or_else(|| "GIF contains zero frames".to_owned())?;
            return Ok(LoadedPayload::Static(single));
        }

        return Ok(LoadedPayload::Animated(decoded));
    }

    let dyn_img = reader
        .decode()
        .map_err(|err| format!("Failed to decode image: {err}"))?;
    let rgba = downscale_cover(dyn_img.to_rgba8(), static_target.0, static_target.1);
    Ok(LoadedPayload::Static(Arc::new(rgba_to_color_image(rgba))))
}

fn frame_delay(delay: Delay) -> Duration {
    let (num, den) = delay.numer_denom_ms();
    if num == 0 || den == 0 {
        Duration::from_millis(100)
    } else {
        let ms = (f64::from(num) / f64::from(den)).round() as u64;
        Duration::from_millis(ms.max(16))
    }
}

fn downscale_cover(image: RgbaImage, target_w: u32, target_h: u32) -> RgbaImage {
    let (w, h) = image.dimensions();
    if w <= target_w && h <= target_h {
        return image;
    }

    let cover_scale = (target_w as f32 / w as f32).max(target_h as f32 / h as f32);
    let mut dst_w = ((w as f32) * cover_scale).round().max(1.0) as u32;
    let mut dst_h = ((h as f32) * cover_scale).round().max(1.0) as u32;

    if dst_w > MAX_ASPECT_SIDE || dst_h > MAX_ASPECT_SIDE {
        let cap_scale =
            (MAX_ASPECT_SIDE as f32 / dst_w as f32).min(MAX_ASPECT_SIDE as f32 / dst_h as f32);
        dst_w = ((dst_w as f32) * cap_scale).round().max(1.0) as u32;
        dst_h = ((dst_h as f32) * cap_scale).round().max(1.0) as u32;
    }

    if dst_w >= w && dst_h >= h {
        return image;
    }

    image::imageops::resize(&image, dst_w, dst_h, FilterType::Triangle)
}

fn rgba_to_color_image(image: RgbaImage) -> ColorImage {
    let size = [image.width() as usize, image.height() as usize];
    ColorImage::from_rgba_unmultiplied(size, image.as_raw())
}

pub fn cover_uv(tex_size: Vec2, target_size: Vec2) -> Rect {
    if tex_size.x <= 0.0 || tex_size.y <= 0.0 || target_size.x <= 0.0 || target_size.y <= 0.0 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }

    let tex_aspect = tex_size.x / tex_size.y;
    let target_aspect = target_size.x / target_size.y;

    if tex_aspect > target_aspect {
        let u_width = target_aspect / tex_aspect;
        let margin = (1.0 - u_width) * 0.5;
        Rect::from_min_max(Pos2::new(margin, 0.0), Pos2::new(1.0 - margin, 1.0))
    } else {
        let v_height = tex_aspect / target_aspect;
        let margin = (1.0 - v_height) * 0.5;
        Rect::from_min_max(Pos2::new(0.0, margin), Pos2::new(1.0, 1.0 - margin))
    }
}
