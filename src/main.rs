#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod background;
#[cfg_attr(not(windows), allow(dead_code))]
mod config;
#[cfg(windows)]
mod cps;
#[cfg(windows)]
mod engine;
#[cfg_attr(not(windows), allow(dead_code))]
mod i18n;
#[cfg(windows)]
mod overlay;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn load_window_icon() -> Option<std::sync::Arc<eframe::egui::IconData>> {
    const ICON_BYTES: &[u8] = include_bytes!("../assets/icon.ico");
    let dyn_img = image::load_from_memory_with_format(ICON_BYTES, image::ImageFormat::Ico).ok()?;
    let rgba = dyn_img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(std::sync::Arc::new(eframe::egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    }))
}

#[cfg(windows)]
fn parse_screenshot_dir() -> Result<Option<std::path::PathBuf>, String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--screenshot" {
            let dir = args
                .next()
                .ok_or_else(|| "missing <output_dir> after --screenshot".to_owned())?;
            return Ok(Some(std::path::PathBuf::from(dir)));
        }
        if let Some(dir) = arg.strip_prefix("--screenshot=") {
            if dir.is_empty() {
                return Err("missing <output_dir> after --screenshot=".to_owned());
            }
            return Ok(Some(std::path::PathBuf::from(dir)));
        }
    }
    Ok(None)
}

#[cfg(windows)]
fn main() -> eframe::Result {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let screenshot_dir = match parse_screenshot_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("MesClicker: {err}");
            std::process::exit(2);
        }
    };

    let initial_config = if screenshot_dir.is_some() {
        config::Config::demo_for_screenshot()
    } else {
        config::Config::load_or_default()
    };

    let start_hidden = initial_config.start_minimized_to_tray && screenshot_dir.is_none();
    let cps = cps::CpsCounter::new();
    let engine = engine::Engine::new(&initial_config, cps.mouse_state());
    let config = Arc::new(Mutex::new(initial_config));
    let screenshot_failed = Arc::new(AtomicBool::new(false));
    let failed_flag = Arc::clone(&screenshot_failed);

    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([540.0, 620.0])
        .with_min_inner_size([500.0, 460.0])
        .with_resizable(true)
        .with_decorations(false)
        .with_transparent(false);
    if start_hidden {
        viewport = viewport.with_visible(false);
    }
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let native_options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport,
        ..Default::default()
    };

    let res = eframe::run_native(
        "MesClicker",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(ui::MesClickerApp::new(
                cc,
                config,
                engine,
                cps,
                screenshot_dir,
                failed_flag,
            )))
        }),
    );

    if screenshot_failed.load(Ordering::Acquire) {
        std::process::exit(1);
    }

    res
}

#[cfg(not(windows))]
fn main() {
    eprintln!("MesClicker is a Windows-only application.");
}
