//! Persistent application configuration.
//!
//! The config is stored as pretty JSON next to the executable when that
//! location is writable, otherwise in `%APPDATA%\MesClicker\config.json`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const APP_NAME: &str = "MesClicker";
const CONFIG_FILE: &str = "mesclicker.json";

pub const MIN_CPS: f64 = 1.0;
pub const MAX_CPS: f64 = 50_000.0;

/// Windows Virtual-Key code wrapper serialized directly as a `u16` in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Hotkey(pub u16);

impl Hotkey {
    pub fn is_side_mouse(self) -> bool {
        matches!(self.0, 0x05 | 0x06)
    }

    pub fn name(self) -> String {
        vk_to_name(self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    #[default]
    En,
    Ru,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClickButton {
    #[default]
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClickMode {
    #[default]
    Toggle,
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RampCurve {
    #[default]
    Linear,
    EaseOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OverlayDisplay {
    #[default]
    Both,
    LeftOnly,
    RightOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub enabled: bool,
    pub locked: bool,
    pub auto_size: bool,
    pub width: f32,
    pub height: f32,
    pub font_size: f32,
    pub bg_opacity: f32,
    pub opacity: f32,
    pub show_border: bool,
    pub highlight_on_active: bool,
    pub display: OverlayDisplay,
    pub text_format: String,
    pub text_color: [u8; 3],
    pub pos: [f32; 2],
    pub background_path: Option<PathBuf>,
    pub background_dimming: f32,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            locked: true,
            auto_size: true,
            width: 140.0,
            height: 40.0,
            font_size: 16.0,
            bg_opacity: 0.72,
            opacity: 1.0,
            show_border: true,
            highlight_on_active: true,
            display: OverlayDisplay::Both,
            text_format: "{left} | {right}".to_owned(),
            text_color: [236, 238, 242],
            pos: [24.0, 24.0],
            background_path: None,
            background_dimming: 0.40,
        }
    }
}

impl OverlayConfig {
    pub fn sanitize(&mut self) {
        self.width = clamp_finite_f32(self.width, 60.0, 800.0, 140.0);
        self.height = clamp_finite_f32(self.height, 24.0, 400.0, 40.0);
        self.font_size = clamp_finite_f32(self.font_size, 10.0, 48.0, 16.0);
        self.bg_opacity = clamp_finite_f32(self.bg_opacity, 0.0, 1.0, 0.72);
        self.opacity = clamp_finite_f32(self.opacity, 0.10, 1.0, 1.0);
        self.background_dimming = clamp_finite_f32(self.background_dimming, 0.0, 0.95, 0.40);
        if self.text_format.trim().is_empty() {
            self.text_format = "{left} | {right}".to_owned();
        }
        self.pos[0] = clamp_finite_f32(self.pos[0], 0.0, 16_384.0, 24.0);
        self.pos[1] = clamp_finite_f32(self.pos[1], 0.0, 16_384.0, 24.0);
    }

    pub fn format_text(&self, left: f64, right: f64) -> String {
        let l = format_cps_value(left);
        let r = format_cps_value(right);
        let t = format_cps_value(left + right);

        let text = match self.display {
            OverlayDisplay::Both => self
                .text_format
                .replace("{left}", &l)
                .replace("{right}", &r)
                .replace("{total}", &t),
            OverlayDisplay::LeftOnly => {
                if self.text_format.contains("{left}") && !self.text_format.contains("{right}") {
                    self.text_format
                        .replace("{left}", &l)
                        .replace("{total}", &l)
                } else {
                    format!("{l} CPS")
                }
            }
            OverlayDisplay::RightOnly => {
                if self.text_format.contains("{right}") && !self.text_format.contains("{left}") {
                    self.text_format
                        .replace("{right}", &r)
                        .replace("{total}", &r)
                } else {
                    format!("{r} CPS")
                }
            }
        };

        if text.is_empty() {
            format!("{l} | {r}")
        } else {
            text
        }
    }
}

fn format_cps_value(value: f64) -> String {
    if !value.is_finite() {
        return "0".to_owned();
    }
    if (value - value.round()).abs() < 0.05 {
        format!("{:.0}", value.round())
    } else {
        format!("{value:.1}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClickProfile {
    pub name: String,
    pub cps: f64,
    pub turbo_enabled: bool,
    pub turbo_cps: f64,
    pub turbo_uncapped: bool,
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
    #[serde(rename = "hotkey_vk")]
    pub hotkey: Option<Hotkey>,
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

impl Default for ClickProfile {
    fn default() -> Self {
        Self {
            name: "Default".to_owned(),
            cps: 10.0,
            turbo_enabled: false,
            turbo_cps: 500.0,
            turbo_uncapped: false,
            jitter_enabled: true,
            jitter_min_cps: 8.0,
            jitter_max_cps: 12.0,
            ramp_enabled: false,
            ramp_start_cps: 4.0,
            ramp_duration_ms: 1500.0,
            ramp_curve: RampCurve::Linear,
            duty_enabled: true,
            duty_min: 0.30,
            duty_max: 0.45,
            button: ClickButton::Left,
            mode: ClickMode::Toggle,
            hotkey: Some(Hotkey(0x75)),
            burst_enabled: false,
            burst_clicks: 2,
            burst_gap_ms: 15.0,
            spike_enabled: true,
            spike_chance: 0.02,
            spike_min_ms: 60.0,
            spike_max_ms: 180.0,
            click_limit: 0,
            disable_in_own_window: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Target clicks per second (1..=50_000).
    pub cps: f64,

    /// Legacy field kept for backwards-compatible config loading.
    pub turbo_enabled: bool,
    pub turbo_cps: f64,
    /// Max / Uncapped CPS mode (no rate limit).
    pub turbo_uncapped: bool,

    /// Enables normally-distributed CPS jitter between `jitter_min_cps` and `jitter_max_cps`.
    pub jitter_enabled: bool,
    pub jitter_min_cps: f64,
    pub jitter_max_cps: f64,

    /// Smoothly ramps CPS from `ramp_start_cps` to `cps` over `ramp_duration_ms`.
    pub ramp_enabled: bool,
    pub ramp_start_cps: f64,
    pub ramp_duration_ms: f64,
    pub ramp_curve: RampCurve,

    /// Enables artificial hold duration (`duty_min`..=`duty_max`).
    /// When disabled, sends Down -> Up as fast as possible.
    pub duty_enabled: bool,
    /// Fraction of the click interval spent with the button held down.
    pub duty_min: f64,
    pub duty_max: f64,

    pub button: ClickButton,
    pub mode: ClickMode,

    /// Windows virtual-key code (`u16`). `None` clears the bind.
    #[serde(rename = "hotkey_vk")]
    pub hotkey: Option<Hotkey>,

    /// Suppress MB4/MB5 side-button events in browsers/apps while bound.
    pub block_hotkey_in_apps: bool,

    /// Optional burst / double-click mode.
    pub burst_enabled: bool,
    pub burst_clicks: u32,
    pub burst_gap_ms: f64,

    /// Rare human-like micro-pauses.
    pub spike_enabled: bool,
    pub spike_chance: f64,
    pub spike_min_ms: f64,
    pub spike_max_ms: f64,

    /// Stop automatically after this many clicks. 0 means unlimited.
    pub click_limit: u64,

    /// Do not click while the MesClicker window itself is focused.
    pub disable_in_own_window: bool,

    /// Minimize to system tray instead of exiting when clicking the close button (X).
    pub minimize_to_tray_on_close: bool,

    /// Start the application hidden in the system tray.
    pub start_minimized_to_tray: bool,

    /// Background image or GIF selected in the UI.
    pub background_path: Option<PathBuf>,

    /// Darkening overlay opacity over the background image (0.0..=0.95).
    pub background_dimming: f32,

    /// Card/panel surface opacity (0.45..=1.0).
    pub panel_opacity: f32,

    /// Restrained UI accent color (sRGB).
    pub accent_color: [u8; 3],

    /// Saved clicker presets.
    pub profiles: Vec<ClickProfile>,

    /// Last selected preset name, if any.
    pub active_profile: Option<String>,

    /// Settings for the CPS overlay window.
    pub overlay: OverlayConfig,

    /// Interface language.
    pub language: Language,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cps: 10.0,
            turbo_enabled: false,
            turbo_cps: 500.0,
            turbo_uncapped: false,
            jitter_enabled: true,
            jitter_min_cps: 8.0,
            jitter_max_cps: 12.0,
            ramp_enabled: false,
            ramp_start_cps: 4.0,
            ramp_duration_ms: 1500.0,
            ramp_curve: RampCurve::Linear,
            duty_enabled: true,
            duty_min: 0.30,
            duty_max: 0.45,
            button: ClickButton::Left,
            mode: ClickMode::Toggle,
            hotkey: Some(Hotkey(0x75)), // F6
            block_hotkey_in_apps: false,
            burst_enabled: false,
            burst_clicks: 2,
            burst_gap_ms: 15.0,
            spike_enabled: true,
            spike_chance: 0.02,
            spike_min_ms: 60.0,
            spike_max_ms: 180.0,
            click_limit: 0,
            disable_in_own_window: true,
            minimize_to_tray_on_close: true,
            start_minimized_to_tray: false,
            background_path: None,
            background_dimming: 0.60,
            panel_opacity: 0.94,
            accent_color: [130, 175, 218],
            profiles: vec![ClickProfile::default()],
            active_profile: Some("Default".to_owned()),
            overlay: OverlayConfig::default(),
            language: Language::En,
        }
    }
}

impl Config {
    /// Deterministic showcase preset used by the automated `--screenshot` mode.
    pub fn demo_for_screenshot() -> Self {
        let mut cfg = Self {
            cps: 14.0,
            jitter_enabled: true,
            jitter_min_cps: 12.0,
            jitter_max_cps: 16.0,
            ramp_enabled: false,
            duty_enabled: true,
            duty_min: 0.32,
            duty_max: 0.44,
            button: ClickButton::Left,
            mode: ClickMode::Hold,
            hotkey: Some(Hotkey(0x05)), // MB4
            block_hotkey_in_apps: true,
            burst_enabled: false,
            spike_enabled: true,
            click_limit: 0,
            disable_in_own_window: true,
            minimize_to_tray_on_close: false,
            start_minimized_to_tray: false,
            background_path: None,
            background_dimming: 0.60,
            panel_opacity: 0.94,
            accent_color: [130, 175, 218],
            overlay: OverlayConfig {
                enabled: true,
                locked: true,
                font_size: 16.0,
                bg_opacity: 0.78,
                show_border: true,
                highlight_on_active: true,
                display: OverlayDisplay::Both,
                text_format: "{left} | {right}".to_owned(),
                text_color: [236, 238, 242],
                pos: [24.0, 24.0],
                ..OverlayConfig::default()
            },
            ..Default::default()
        };
        cfg.sanitize();
        cfg
    }

    /// Returns `true` when jitter and smooth ramp are disabled (fast deterministic CPS).
    pub fn is_hard_mode(&self) -> bool {
        !self.jitter_enabled && !self.ramp_enabled && !self.burst_enabled && !self.spike_enabled
    }

    /// Disables all randomization, ramp, burst, spike, and artificial hold delays.
    pub fn enable_hard_mode(&mut self) {
        self.jitter_enabled = false;
        self.ramp_enabled = false;
        self.burst_enabled = false;
        self.spike_enabled = false;
        self.duty_enabled = false;
    }

    /// Loads the first available config file, falling back to defaults.
    pub fn load_or_default() -> Self {
        match Self::try_load() {
            Ok(Some(config)) => config,
            Ok(None) => Self::default(),
            Err(err) => {
                eprintln!("MesClicker: could not load config: {err}");
                Self::default()
            }
        }
    }

    /// Loads the config without falling back to defaults on I/O errors.
    pub fn try_load() -> io::Result<Option<Self>> {
        for path in Self::candidate_paths() {
            if !path.is_file() {
                continue;
            }

            let data = fs::read_to_string(&path)?;
            let mut config: Self = serde_json::from_str(data.trim_start_matches('\u{FEFF}'))
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            if config.turbo_enabled {
                config.cps = config.turbo_cps.max(config.cps);
                config.turbo_enabled = false;
            }
            for profile in &mut config.profiles {
                if profile.turbo_enabled {
                    profile.cps = profile.turbo_cps.max(profile.cps);
                    profile.turbo_enabled = false;
                }
            }
            config.sanitize();
            return Ok(Some(config));
        }

        Ok(None)
    }

    /// Saves the config next to the executable, or in AppData if that fails.
    ///
    /// Returns the path that was actually written.
    pub fn save(&self) -> io::Result<PathBuf> {
        let mut config = self.clone();
        config.sanitize();

        let data = serde_json::to_string_pretty(&config)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

        let mut last_error = None;
        for path in Self::save_paths() {
            match write_atomic(&path, &data) {
                Ok(()) => return Ok(path),
                Err(err) => last_error = Some(err),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no writable config location")
        }))
    }

    /// Clamps all user-editable values into safe ranges.
    pub fn sanitize(&mut self) {
        sanitize_click_fields(
            &mut self.cps,
            &mut self.turbo_cps,
            &mut self.jitter_min_cps,
            &mut self.jitter_max_cps,
            &mut self.ramp_start_cps,
            &mut self.ramp_duration_ms,
            &mut self.duty_min,
            &mut self.duty_max,
            &mut self.burst_clicks,
            &mut self.burst_gap_ms,
            &mut self.spike_chance,
            &mut self.spike_min_ms,
            &mut self.spike_max_ms,
            &mut self.hotkey,
        );

        self.background_dimming = clamp_finite_f32(self.background_dimming, 0.0, 0.95, 0.60);
        self.panel_opacity = clamp_finite_f32(self.panel_opacity, 0.45, 1.0, 0.94);
        self.overlay.sanitize();

        for profile in &mut self.profiles {
            sanitize_click_fields(
                &mut profile.cps,
                &mut profile.turbo_cps,
                &mut profile.jitter_min_cps,
                &mut profile.jitter_max_cps,
                &mut profile.ramp_start_cps,
                &mut profile.ramp_duration_ms,
                &mut profile.duty_min,
                &mut profile.duty_max,
                &mut profile.burst_clicks,
                &mut profile.burst_gap_ms,
                &mut profile.spike_chance,
                &mut profile.spike_min_ms,
                &mut profile.spike_max_ms,
                &mut profile.hotkey,
            );
        }
    }

    /// Saves the current clicker settings under `name`, overwriting any existing profile with the same name.
    pub fn save_profile(&mut self, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }

        let profile = ClickProfile {
            name: trimmed.to_owned(),
            cps: self.cps,
            turbo_enabled: self.turbo_enabled,
            turbo_cps: self.turbo_cps,
            turbo_uncapped: self.turbo_uncapped,
            jitter_enabled: self.jitter_enabled,
            jitter_min_cps: self.jitter_min_cps,
            jitter_max_cps: self.jitter_max_cps,
            ramp_enabled: self.ramp_enabled,
            ramp_start_cps: self.ramp_start_cps,
            ramp_duration_ms: self.ramp_duration_ms,
            ramp_curve: self.ramp_curve,
            duty_enabled: self.duty_enabled,
            duty_min: self.duty_min,
            duty_max: self.duty_max,
            button: self.button,
            mode: self.mode,
            hotkey: self.hotkey,
            burst_enabled: self.burst_enabled,
            burst_clicks: self.burst_clicks,
            burst_gap_ms: self.burst_gap_ms,
            spike_enabled: self.spike_enabled,
            spike_chance: self.spike_chance,
            spike_min_ms: self.spike_min_ms,
            spike_max_ms: self.spike_max_ms,
            click_limit: self.click_limit,
            disable_in_own_window: self.disable_in_own_window,
        };

        if let Some(existing) = self
            .profiles
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(trimmed))
        {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
        self.active_profile = Some(trimmed.to_owned());
    }

    /// Applies the profile at `index` to the active clicker settings.
    pub fn apply_profile(&mut self, index: usize) -> bool {
        let Some(profile) = self.profiles.get(index).cloned() else {
            return false;
        };

        self.cps = if profile.turbo_enabled {
            profile.turbo_cps.max(profile.cps)
        } else {
            profile.cps
        };
        self.turbo_enabled = false;
        self.turbo_cps = profile.turbo_cps;
        self.turbo_uncapped = profile.turbo_uncapped;
        self.jitter_enabled = profile.jitter_enabled;
        self.jitter_min_cps = profile.jitter_min_cps;
        self.jitter_max_cps = profile.jitter_max_cps;
        self.ramp_enabled = profile.ramp_enabled;
        self.ramp_start_cps = profile.ramp_start_cps;
        self.ramp_duration_ms = profile.ramp_duration_ms;
        self.ramp_curve = profile.ramp_curve;
        self.duty_enabled = profile.duty_enabled;
        self.duty_min = profile.duty_min;
        self.duty_max = profile.duty_max;
        self.button = profile.button;
        self.mode = profile.mode;
        self.hotkey = profile.hotkey;
        self.burst_enabled = profile.burst_enabled;
        self.burst_clicks = profile.burst_clicks;
        self.burst_gap_ms = profile.burst_gap_ms;
        self.spike_enabled = profile.spike_enabled;
        self.spike_chance = profile.spike_chance;
        self.spike_min_ms = profile.spike_min_ms;
        self.spike_max_ms = profile.spike_max_ms;
        self.click_limit = profile.click_limit;
        self.disable_in_own_window = profile.disable_in_own_window;
        self.active_profile = Some(profile.name);
        self.sanitize();
        true
    }

    /// Deletes the profile at `index`, clearing `active_profile` if it matched.
    pub fn delete_profile(&mut self, index: usize) -> bool {
        if index >= self.profiles.len() {
            return false;
        }
        let removed = self.profiles.remove(index);
        if self.active_profile.as_deref() == Some(removed.name.as_str()) {
            self.active_profile = None;
        }
        true
    }

    /// Human-readable hotkey name for the UI.
    pub fn hotkey_label(&self) -> String {
        self.hotkey.map_or_else(|| "None".to_owned(), Hotkey::name)
    }

    /// Returns the assigned side mouse button VK (`0x05` MB4 or `0x06` MB5)
    /// when `block_hotkey_in_apps` is enabled.
    pub fn blocked_side_vk(&self) -> Option<u16> {
        if !self.block_hotkey_in_apps {
            return None;
        }
        self.hotkey.filter(|hk| hk.is_side_mouse()).map(|hk| hk.0)
    }

    fn candidate_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();

        if let Some(path) = exe_config_path() {
            paths.push(path);
        }
        if let Some(path) = appdata_config_path() {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }

        paths
    }

    fn save_paths() -> Vec<PathBuf> {
        Self::candidate_paths()
    }
}

#[allow(clippy::too_many_arguments)]
fn sanitize_click_fields(
    cps: &mut f64,
    turbo_cps: &mut f64,
    jitter_min_cps: &mut f64,
    jitter_max_cps: &mut f64,
    ramp_start_cps: &mut f64,
    ramp_duration_ms: &mut f64,
    duty_min: &mut f64,
    duty_max: &mut f64,
    burst_clicks: &mut u32,
    burst_gap_ms: &mut f64,
    spike_chance: &mut f64,
    spike_min_ms: &mut f64,
    spike_max_ms: &mut f64,
    hotkey: &mut Option<Hotkey>,
) {
    *cps = clamp_finite(*cps, MIN_CPS, MAX_CPS, 10.0);
    *turbo_cps = clamp_finite(*turbo_cps, 100.0, MAX_CPS, 500.0);

    *jitter_min_cps = clamp_finite(*jitter_min_cps, MIN_CPS, MAX_CPS, 8.0);
    *jitter_max_cps = clamp_finite(*jitter_max_cps, MIN_CPS, MAX_CPS, 12.0);
    if *jitter_min_cps > *jitter_max_cps {
        std::mem::swap(jitter_min_cps, jitter_max_cps);
    }

    *ramp_start_cps = clamp_finite(*ramp_start_cps, MIN_CPS, MAX_CPS, 4.0);
    *ramp_duration_ms = clamp_finite(*ramp_duration_ms, 50.0, 60_000.0, 1500.0);

    *duty_min = clamp_finite(*duty_min, 0.01, 0.95, 0.30);
    *duty_max = clamp_finite(*duty_max, 0.01, 0.95, 0.45);
    if *duty_min > *duty_max {
        std::mem::swap(duty_min, duty_max);
    }

    *burst_clicks = (*burst_clicks).clamp(1, 10);
    *burst_gap_ms = clamp_finite(*burst_gap_ms, 0.0, 500.0, 15.0);

    *spike_chance = clamp_finite(*spike_chance, 0.0, 1.0, 0.02);
    *spike_min_ms = clamp_finite(*spike_min_ms, 0.0, 5000.0, 60.0);
    *spike_max_ms = clamp_finite(*spike_max_ms, 0.0, 5000.0, 180.0);
    if *spike_min_ms > *spike_max_ms {
        std::mem::swap(spike_min_ms, spike_max_ms);
    }

    if let Some(Hotkey(vk)) = *hotkey {
        if vk == 0 || vk > 0xFE {
            *hotkey = None;
        }
    }
}

fn clamp_finite(value: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

fn clamp_finite_f32(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

fn exe_config_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(CONFIG_FILE))
}

fn appdata_config_path() -> Option<PathBuf> {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(appdata).join(APP_NAME).join(CONFIG_FILE));
    }

    if let Some(home) = std::env::var_os("USERPROFILE") {
        return Some(
            PathBuf::from(home)
                .join("AppData")
                .join("Roaming")
                .join(APP_NAME)
                .join(CONFIG_FILE),
        );
    }

    None
}

fn write_atomic(path: &Path, data: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let temp = path.with_extension("json.tmp");
    fs::write(&temp, data)?;

    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            // On Windows, rename does not replace an existing file.
            if path.is_file() {
                fs::remove_file(path)?;
                fs::rename(&temp, path)
            } else {
                let _ = fs::remove_file(&temp);
                Err(rename_error)
            }
        }
    }
}

/// Converts a Windows Virtual-Key code (`u16`) into a short, readable UI name.
pub fn vk_to_name(vk: u16) -> String {
    match vk {
        0x01 => "LMB".to_owned(),
        0x02 => "RMB".to_owned(),
        0x04 => "MMB".to_owned(),
        0x05 => "MB4".to_owned(),
        0x06 => "MB5".to_owned(),
        0x08 => "Backspace".to_owned(),
        0x09 => "Tab".to_owned(),
        0x0C => "Clear".to_owned(),
        0x0D => "Enter".to_owned(),
        0x10 => "Shift".to_owned(),
        0x11 => "Ctrl".to_owned(),
        0x12 => "Alt".to_owned(),
        0x13 => "Pause".to_owned(),
        0x14 => "Caps".to_owned(),
        0x1B => "Esc".to_owned(),
        0x20 => "Space".to_owned(),
        0x21 => "PgUp".to_owned(),
        0x22 => "PgDn".to_owned(),
        0x23 => "End".to_owned(),
        0x24 => "Home".to_owned(),
        0x25 => "Left".to_owned(),
        0x26 => "Up".to_owned(),
        0x27 => "Right".to_owned(),
        0x28 => "Down".to_owned(),
        0x2C => "PrtSc".to_owned(),
        0x2D => "Ins".to_owned(),
        0x2E => "Del".to_owned(),
        0x30..=0x39 => char::from_u32(u32::from(vk)).unwrap_or('?').to_string(),
        0x41..=0x5A => char::from_u32(u32::from(vk)).unwrap_or('?').to_string(),
        0x5B => "LWin".to_owned(),
        0x5C => "RWin".to_owned(),
        0x5D => "Menu".to_owned(),
        0x60..=0x69 => format!("Numpad {}", vk - 0x60),
        0x6A => "Numpad *".to_owned(),
        0x6B => "Numpad +".to_owned(),
        0x6C => "Numpad Sep".to_owned(),
        0x6D => "Numpad -".to_owned(),
        0x6E => "Numpad .".to_owned(),
        0x6F => "Numpad /".to_owned(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x90 => "NumLock".to_owned(),
        0x91 => "ScrollLock".to_owned(),
        0xA0 => "LShift".to_owned(),
        0xA1 => "RShift".to_owned(),
        0xA2 => "LCtrl".to_owned(),
        0xA3 => "RCtrl".to_owned(),
        0xA4 => "LAlt".to_owned(),
        0xA5 => "RAlt".to_owned(),
        0xBA => ";".to_owned(),
        0xBB => "=".to_owned(),
        0xBC => ",".to_owned(),
        0xBD => "-".to_owned(),
        0xBE => ".".to_owned(),
        0xBF => "/".to_owned(),
        0xC0 => "`".to_owned(),
        0xDB => "[".to_owned(),
        0xDC => "\\".to_owned(),
        0xDD => "]".to_owned(),
        0xDE => "'".to_owned(),
        _ => winapi_key_name(vk).unwrap_or_else(|| format!("VK_0x{vk:02X}")),
    }
}

#[cfg(windows)]
fn winapi_key_name(vk: u16) -> Option<String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyNameTextW, MapVirtualKeyW, MAPVK_VK_TO_VSC,
    };

    let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) };
    if scan == 0 {
        return None;
    }

    let lparam = (scan as i32) << 16;
    let mut buf = [0u16; 64];
    let len = unsafe { GetKeyNameTextW(lparam, &mut buf) };
    if len <= 0 {
        return None;
    }

    let name = String::from_utf16_lossy(&buf[..len as usize])
        .trim()
        .to_owned();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

#[cfg(not(windows))]
fn winapi_key_name(_vk: u16) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_clamps_and_orders_ranges() {
        let mut cfg = Config {
            cps: 500.0,
            turbo_cps: 99_999.0,
            jitter_min_cps: 25.0,
            jitter_max_cps: 5.0,
            ramp_start_cps: 0.0,
            ramp_duration_ms: 10.0,
            duty_min: 0.90,
            duty_max: 0.20,
            burst_clicks: 99,
            burst_gap_ms: -5.0,
            spike_chance: 2.0,
            spike_min_ms: 400.0,
            spike_max_ms: 50.0,
            hotkey: Some(Hotkey(0)),
            ..Default::default()
        };

        cfg.sanitize();

        assert_eq!(cfg.cps, 500.0);
        assert_eq!(cfg.turbo_cps, MAX_CPS);
        assert_eq!(cfg.jitter_min_cps, 5.0);
        assert_eq!(cfg.jitter_max_cps, 25.0);
        assert_eq!(cfg.ramp_start_cps, 1.0);
        assert_eq!(cfg.ramp_duration_ms, 50.0);
        assert_eq!(cfg.duty_min, 0.20);
        assert_eq!(cfg.duty_max, 0.90);
        assert_eq!(cfg.burst_clicks, 10);
        assert_eq!(cfg.burst_gap_ms, 0.0);
        assert_eq!(cfg.spike_chance, 1.0);
        assert_eq!(cfg.spike_min_ms, 50.0);
        assert_eq!(cfg.spike_max_ms, 400.0);
        assert_eq!(cfg.hotkey, None);
    }

    #[test]
    fn json_roundtrip_preserves_config() {
        let mut cfg = Config::default();
        cfg.cps = 1250.5;
        cfg.ramp_enabled = true;
        cfg.ramp_start_cps = 10.0;
        cfg.ramp_duration_ms = 2200.0;
        cfg.duty_enabled = false;
        cfg.minimize_to_tray_on_close = false;
        cfg.start_minimized_to_tray = true;
        cfg.button = ClickButton::Right;
        cfg.mode = ClickMode::Hold;
        cfg.hotkey = Some(Hotkey(0x05));
        cfg.block_hotkey_in_apps = true;
        cfg.language = Language::Ru;
        cfg.click_limit = 250;

        let json = serde_json::to_string_pretty(&cfg).expect("serialize config");
        assert!(json.contains("\"hotkey_vk\": 5"));
        let parsed: Config = serde_json::from_str(&json).expect("deserialize config");

        assert_eq!(parsed.cps, 1250.5);
        assert!(parsed.ramp_enabled);
        assert_eq!(parsed.ramp_start_cps, 10.0);
        assert_eq!(parsed.ramp_duration_ms, 2200.0);
        assert!(!parsed.duty_enabled);
        assert!(!parsed.minimize_to_tray_on_close);
        assert!(parsed.start_minimized_to_tray);
        assert_eq!(parsed.button, ClickButton::Right);
        assert_eq!(parsed.mode, ClickMode::Hold);
        assert_eq!(parsed.hotkey, Some(Hotkey(0x05)));
        assert_eq!(parsed.hotkey_label(), "MB4");
        assert!(parsed.block_hotkey_in_apps);
        assert_eq!(parsed.language, Language::Ru);
        assert_eq!(parsed.blocked_side_vk(), Some(0x05));
        assert_eq!(parsed.click_limit, 250);
    }

    #[test]
    fn legacy_json_without_new_fields_loads_with_defaults() {
        let legacy_json = r#"{
            "cps": 18.0,
            "jitter_enabled": false,
            "hotkey_vk": 117
        }"#;
        let mut parsed: Config = serde_json::from_str(legacy_json).expect("deserialize legacy");
        parsed.sanitize();
        assert_eq!(parsed.cps, 18.0);
        assert!(!parsed.jitter_enabled);
        assert!(!parsed.ramp_enabled);
        assert!(parsed.duty_enabled);
        assert!(parsed.minimize_to_tray_on_close);
        assert!(!parsed.start_minimized_to_tray);
    }

    #[test]
    fn vk_to_name_covers_mouse_modifiers_and_numpad() {
        assert_eq!(vk_to_name(0x01), "LMB");
        assert_eq!(vk_to_name(0x02), "RMB");
        assert_eq!(vk_to_name(0x04), "MMB");
        assert_eq!(vk_to_name(0x05), "MB4");
        assert_eq!(vk_to_name(0x06), "MB5");
        assert_eq!(vk_to_name(0x14), "Caps");
        assert_eq!(vk_to_name(0x60), "Numpad 0");
        assert_eq!(vk_to_name(0x69), "Numpad 9");
        assert_eq!(vk_to_name(0x87), "F24");
        assert_eq!(vk_to_name(0xA0), "LShift");
        assert_eq!(vk_to_name(0xA3), "RCtrl");
        assert_eq!(vk_to_name(0xA4), "LAlt");
    }

    #[test]
    fn profile_save_apply_and_delete_roundtrip() {
        let mut cfg = Config::default();
        cfg.cps = 22.0;
        cfg.button = ClickButton::Middle;
        cfg.save_profile("PvP");

        assert_eq!(cfg.active_profile.as_deref(), Some("PvP"));
        assert_eq!(cfg.profiles.len(), 2);

        cfg.cps = 5.0;
        cfg.button = ClickButton::Left;
        assert!(cfg.apply_profile(1));
        assert_eq!(cfg.cps, 22.0);
        assert_eq!(cfg.button, ClickButton::Middle);

        assert!(cfg.delete_profile(1));
        assert!(cfg.active_profile.is_none());
        assert_eq!(cfg.profiles.len(), 1);
    }

    #[test]
    fn overlay_preview_respects_display_mode() {
        let mut overlay = OverlayConfig::default();
        assert_eq!(overlay.format_text(14.0, 0.0), "14 | 0");
        assert_eq!(overlay.format_text(10.5, 4.0), "10.5 | 4");

        overlay.display = OverlayDisplay::LeftOnly;
        assert_eq!(overlay.format_text(14.0, 4.0), "14 CPS");

        overlay.display = OverlayDisplay::RightOnly;
        assert_eq!(overlay.format_text(10.5, 4.0), "4 CPS");
    }
}
