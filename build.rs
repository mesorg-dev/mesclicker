//! Build script for embedding the Windows application icon and `.exe` metadata.
//!
//! If `assets/icon.ico` does not exist yet, generates a clean minimalist
//! monochrome icon (32x32 and 64x64) so release builds always succeed.

use std::fs;
use std::io;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    let icon_path = Path::new("assets/icon.ico");
    if !icon_path.is_file() {
        if let Err(err) = generate_default_ico(icon_path) {
            println!("cargo:warning=Could not generate default icon: {err}");
        }
    }

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        if icon_path.is_file() {
            res.set_icon("assets/icon.ico");
        }
        res.set("ProductName", "MesClicker")
            .set("FileDescription", "Ultra-light native Windows auto-clicker")
            .set("InternalName", "mesclicker.exe")
            .set("OriginalFilename", "mesclicker.exe")
            .set("LegalCopyright", "Copyright (c) 2026 @mesorg");

        if let Err(err) = res.compile() {
            panic!("failed to compile Windows resource metadata: {err}");
        }
    }
}

fn generate_default_ico(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let sizes = [32u32, 64u32];
    let mut images = Vec::with_capacity(sizes.len());
    for size in sizes {
        images.push((size, build_bmp_dib_32(size)));
    }

    let count = images.len() as u16;
    let mut out = Vec::new();
    // ICONDIR header: reserved=0, type=1 (ICO), count
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + u32::from(count) * 16;
    for (size, dib) in &images {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim); // bWidth
        out.push(dim); // bHeight
        out.push(0); // bColorCount
        out.push(0); // bReserved
        out.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        out.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        out.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += dib.len() as u32;
    }

    for (_, dib) in images {
        out.extend_from_slice(&dib);
    }

    fs::write(path, out)
}

/// Renders a minimalist monochrome rounded-square icon with a centered
/// crosshair/dot as a 32-bit BGRA DIB (including 1bpp AND mask) for `.ico`.
fn build_bmp_dib_32(size: u32) -> Vec<u8> {
    let and_stride = size.div_ceil(32) * 4;
    let pixel_bytes = (size * size * 4) as usize;
    let and_bytes = (and_stride * size) as usize;
    let mut dib = Vec::with_capacity(40 + pixel_bytes + and_bytes);

    // BITMAPINFOHEADER (40 bytes); biHeight is 2 * size for XOR + AND masks.
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(size as i32).to_le_bytes());
    dib.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // bit count
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&((pixel_bytes + and_bytes) as u32).to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());

    let s = size as f32;
    let half = (s - 1.0) * 0.5;
    let radius = s * 0.22;
    let box_half = s * 0.44;
    let stroke_w = (s / 32.0).max(1.0);

    // BMP rows are stored bottom-up.
    for row in (0..size).rev() {
        for col in 0..size {
            let x = col as f32 - half;
            let y = row as f32 - half;
            let (b, g, r, a) = sample_icon_pixel(x, y, box_half, radius, stroke_w, s);
            dib.push(b);
            dib.push(g);
            dib.push(r);
            dib.push(a);
        }
    }

    // 1bpp AND mask (0 = use per-pixel alpha).
    dib.resize(dib.len() + and_bytes, 0);
    dib
}

fn sample_icon_pixel(
    x: f32,
    y: f32,
    box_half: f32,
    radius: f32,
    stroke_w: f32,
    size: f32,
) -> (u8, u8, u8, u8) {
    // Signed distance to a rounded rectangle centered at (0, 0).
    let qx = x.abs() - (box_half - radius);
    let qy = y.abs() - (box_half - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - radius;

    if outside > 0.75 {
        return (0, 0, 0, 0);
    }

    let edge_alpha = ((0.75 - outside).clamp(0.0, 1.0) * 255.0).round() as u8;
    let dist = (x * x + y * y).sqrt();

    // Inner white dot + subtle outer ring in Nothing OS / Linear monochrome style.
    let dot_r = size * 0.11;
    let ring_r = size * 0.25;
    let ring_half = stroke_w * 0.85;

    if dist <= dot_r {
        return (244, 242, 240, edge_alpha);
    }
    if (dist - ring_r).abs() <= ring_half {
        return (180, 176, 172, edge_alpha);
    }
    if outside >= -stroke_w * 1.1 {
        return (72, 68, 64, edge_alpha);
    }

    (15, 13, 12, edge_alpha)
}
