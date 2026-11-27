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
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, ColorImage, Pos2, Rect, TextureHandle, TextureOptions};
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, Delay, ImageFormat, ImageReader, RgbaImage};

const STATIC_TARGET_W: u32 = 1040;
const STATIC_TARGET_H: u32 = 840;
const GIF_TARGET_W: u32 = 520;
const GIF_TARGET_H: u32 = 420;
const MAX_ASPECT_SIDE: u32 = 1280;
const MAX_GIF_FRAMES: usize = 300;

enum FrameSource {
    Pending(ColorImage),
    Texture(TextureHandle),
}

struct GifFrame {
    delay: Duration,
    source: FrameSource,
}

enum LoadedPayload {
    Static(ColorImage),
    Animated(Vec<(ColorImage, Duration)>),
}

struct LoadMessage {
    generation: u64,
    result: Result<LoadedPayload, String>,
}

enum ActiveBackground {
    None,
    Loading,
    Static(TextureHandle),
    Animated {
        frames: Vec<GifFrame>,
        index: usize,
        next_switch: Instant,
    },
}

pub struct BackgroundManager {
    generation: u64,
    active: ActiveBackground,
    loaded_path: Option<PathBuf>,
    last_error: Option<String>,
    pending_rx: Option<Receiver<LoadMessage>>,
}

impl Default for BackgroundManager {
    fn default() -> Self {
        Self {
            generation: 0,
            active: ActiveBackground::None,
            loaded_path: None,
            last_error: None,
            pending_rx: None,
        }
    }
}

impl BackgroundManager {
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

        let repaint_ctx = ctx.clone();
        if let Err(err) = thread::Builder::new()
            .name("mesclicker-bg-decode".to_owned())
            .spawn(move || {
                let result = decode_background(&path);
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
            ActiveBackground::Static(_) => 1,
            ActiveBackground::Animated { frames, .. } => frames.len(),
            _ => 0,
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
        self.poll_worker(ctx);

        let now = Instant::now();
        let mut next_repaint: Option<Duration> = None;

        let texture_id_and_size = match &mut self.active {
            ActiveBackground::None | ActiveBackground::Loading => None,
            ActiveBackground::Static(handle) => Some((handle.id(), handle.size_vec2())),
            ActiveBackground::Animated {
                frames,
                index,
                next_switch,
            } => {
                if frames.is_empty() {
                    None
                } else {
                    if now >= *next_switch {
                        *index = (*index + 1) % frames.len();
                        *next_switch = now + frames[*index].delay;
                    }

                    let delay = next_switch.saturating_duration_since(now);
                    next_repaint = Some(delay.max(Duration::from_millis(16)));

                    let current_index = *index;
                    let slot = &mut frames[current_index];
                    let handle = match &mut slot.source {
                        FrameSource::Texture(handle) => handle,
                        FrameSource::Pending(_) => {
                            let placeholder = ColorImage::example();
                            let FrameSource::Pending(image) =
                                std::mem::replace(&mut slot.source, FrameSource::Pending(placeholder))
                            else {
                                unreachable!();
                            };
                            let tex = ctx.load_texture(
                                format!("mesclicker-bg-gif-{}-{}", self.generation, current_index),
                                image,
                                TextureOptions::LINEAR,
                            );
                            slot.source = FrameSource::Texture(tex);
                            match &mut slot.source {
                                FrameSource::Texture(handle) => handle,
                                FrameSource::Pending(_) => unreachable!(),
                            }
                        }
                    };

                    Some((handle.id(), handle.size_vec2()))
                }
            }
        };

        if let Some((texture_id, size)) = texture_id_and_size {
            let uv = cover_uv(size, rect.size());
            painter.image(texture_id, rect, uv, Color32::WHITE);

            let scrim_alpha = (dimming.clamp(0.0, 0.95) * 255.0).round() as u8;
            if scrim_alpha > 0 {
                painter.rect_filled(rect, 0.0, Color32::from_black_alpha(scrim_alpha));
            }
        }

        if let Some(delay) = next_repaint {
            ctx.request_repaint_after(delay);
        }
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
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
                let handle = ctx.load_texture(
                    format!("mesclicker-bg-static-{}", self.generation),
                    image,
                    TextureOptions::LINEAR,
                );
                self.active = ActiveBackground::Static(handle);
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
                        source: FrameSource::Pending(image),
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

fn decode_background(path: &Path) -> Result<LoadedPayload, String> {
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
            let rgba = downscale_cover(frame.into_buffer(), GIF_TARGET_W, GIF_TARGET_H);
            let color_image = rgba_to_color_image(rgba);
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
    let rgba = downscale_cover(dyn_img.to_rgba8(), STATIC_TARGET_W, STATIC_TARGET_H);
    Ok(LoadedPayload::Static(rgba_to_color_image(rgba)))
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

fn cover_uv(tex_size: egui::Vec2, target_size: egui::Vec2) -> Rect {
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
