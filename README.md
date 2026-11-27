<div align="center">

# MesClicker

Ultra-light, native Windows auto-clicker with zero idle CPU usage and a click-through CPS overlay.

![Rust](https://img.shields.io/badge/Rust-1.95%2B-18181b?style=flat-square&logo=rust&logoColor=f0f1f4)
![Platform](https://img.shields.io/badge/Windows-x64-18181b?style=flat-square&logo=windows&logoColor=f0f1f4)
![License](https://img.shields.io/github/license/mesorg-dev/mesclicker?style=flat-square&color=18181b)
![Latest Release](https://img.shields.io/github/v/release/mesorg-dev/mesclicker?style=flat-square&color=18181b)
![Binary Size](https://img.shields.io/badge/Binary-~5.4_MB-18181b?style=flat-square)

<br/>

<!-- SCREENSHOTS:START -->
![Preview](assets/preview.png)

<br/>

<table>
  <tr>
    <td align="center"><sub><b>Clicker</b></sub><br/><img src="assets/preview-clicker.png" width="240" alt="Clicker Tab"/></td>
    <td align="center"><sub><b>Overlay</b></sub><br/><img src="assets/preview-overlay.png" width="240" alt="Overlay Tab"/></td>
    <td align="center"><sub><b>Appearance</b></sub><br/><img src="assets/preview-appearance.png" width="240" alt="Appearance Tab"/></td>
  </tr>
</table>
<!-- SCREENSHOTS:END -->

</div>

---

## Features

- **Zero Idle Overhead:** Worker thread sleeps on a `Condvar` when inactive, and the static UI performs zero background repaints when idle or minimized.
- **Native WinAPI Engine:** High-precision click intervals via `SendInput` and `spin_sleep`, supporting `LMB`, `RMB`, and `MMB` in both `Toggle` and `Hold` modes.
- **Humanized Timing:** Base rate from `1` to `100` CPS with Gaussian `Jitter` (`rand_distr::Normal`), randomized `Duty Cycle`, optional `Burst` clicks, `Spike` micro-pauses, click limits, and `Disable in own window` protection.
- **Universal Hotkey System:** Bind any keyboard key (including modifiers `LShift`/`RShift`, `LCtrl`/`RCtrl`, `LAlt`/`RAlt`, `Caps`, `Numpad`, `F1–F24`) or mouse button (`LMB`, `RMB`, `MMB`, `MB4`, `MB5`). Uses physical `WH_MOUSE_LL` tracking (`LLMHF_INJECTED == 0`) so synthetic clicks never interfere with `Hold` triggers, plus optional side-button suppression in browsers and games.
- **Watermark-Free CPS Overlay:** Independent transparent, always-on-top `egui` viewport with OS-level click-through (`MousePassthrough`), unlock-to-drag positioning, custom format/font/opacity, and active accent highlighting.
- **Custom Background & GIF Support:** Supports `PNG`, `JPG`, `WEBP`, and `GIF` wallpapers decoded and downscaled once in a background thread, with frame-timer-driven playback that pauses when minimized.
- **Portable JSON Config & Presets:** Saves settings and clicker profiles cleanly to `mesclicker.json` next to the executable (or `%APPDATA%\MesClicker\`).

---

## Specifications

| Component | Implementation |
| --- | --- |
| GUI / Renderer | `eframe` / `egui` (`glow` backend, frameless `520x420`) |
| Input Injection | WinAPI `SendInput` + `spin_sleep` |
| CPS & Mouse Hook | Non-blocking `WH_MOUSE_LL` thread + `VecDeque` |
| Idle CPU / RAM | `Condvar` sleep, zero-repaint static UI, downscaled GIF cache |
| Distribution | Single standalone `.exe` (LTO, stripped, no runtime dependencies) |

---

## Download & Usage

1. Download the latest `mesclicker.exe` from [GitHub Releases](https://github.com/mesorg-dev/mesclicker/releases/latest).
2. Run `mesclicker.exe` directly — no installer or runtime packages required.
3. Click **Bind** in the `Clicker` tab to assign any keyboard key or mouse button (`Esc` cancels, `Backspace`/`Delete` clears).
4. Open the `Overlay` tab to enable the live CPS readout and click **Unlock / Move Overlay** to position it on screen.

---

## Build from Source

Requires the [Rust toolchain](https://rustup.rs/) on Windows (MSVC).

```bash
git clone https://github.com/mesorg-dev/mesclicker.git
cd mesclicker
cargo build --release
```

The optimized single binary will be written to `target/release/mesclicker.exe`.

---

## Disclaimer

MesClicker is intended for accessibility, testing, and single-player automation. Do not use automated input tools in competitive multiplayer games or anywhere prohibited by terms of service. You are solely responsible for how you use this software.
