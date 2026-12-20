<p align="center">
  <img src="assets/icon.png" width="120" alt="LiVox logo">
</p>

<h1 align="center">LiVox</h1>

<p align="center">
  <b>A lightweight, native Rust screen recorder and livestream studio for Windows.</b><br>
  Scenes, multistreaming and TikTok LIVE in a single small executable, with hardware encoding and the frames kept on the GPU.
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/Rust-2024_edition-000000?logo=rust&logoColor=white"></a>
  <a href="https://github.com/svnnath/LiVox/releases"><img alt="Windows 10/11" src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D6?logo=windows&logoColor=white"></a>
  <a href="LICENSE"><img alt="MIT License" src="https://img.shields.io/badge/License-MIT-green.svg"></a>
</p>

<p align="center">
  <img src="docs/images/main-window.png" width="860" alt="The LiVox main window: preview, scenes, sources, audio mixer and controls">
</p>

---

## Features

**Scenes & capture**
- **Multi-scene GPU compositor (Direct3D 11).** Build scenes from display, window, webcam, image,
  text and browser sources, then move, resize, crop and arrange them in the preview.
  Switch scenes with transitions.
- **GPU smooth motion blur** for capture sources, computed in the compositor.
- **Font Browser.** Search a font catalog and download a family only when you pick it for a text
  source. Nothing is bundled, so the executable stays small.
- **Headless Edge browser source.** Web overlays (alerts, chat widgets) are rendered by a headless
  Microsoft Edge with its own profile, and are closed together with LiVox.

**Streaming**
- **RTMP / RTMPS**, with presets for common platforms or a custom server.
- **Multistream** to several targets at once, each with its own key.
- **Stream delay** for streams that must not be live to the second.
- **Vertical output.** Stream a 9:16 canvas and the landscape one at once, each target choosing
  which.
- **TikTok LIVE.** Sign in, set up the room, and choose the **category / game tag** from inside
  the app.

**Audio**
- **Audio DSP per channel**: noise suppression and the usual mixer filters, with meters.
- **Audio monitoring** to hear a source while you record or stream.
- **Multi-track MP4**: separate audio tracks for editing later, and per-application audio capture.

**Encoding & output**
- **H.264, HEVC (H.265) and AV1**, with a choice of **GPU and encoder**: NVIDIA NVENC, Intel
  Quick Sync or AMD AMF through Media Foundation, with a software fallback.
- Recording, pause, **replay buffer** and screenshots, all on **global hotkeys** (plus
  push-to-talk). A tray icon shows **REC** and **LIVE** at a glance.
- Recordings cut short by a crash or a power cut are repaired at the next start.
- **Auto post-record upscale** to **1440p or 4K** with FFmpeg (Lanczos scaling plus CAS
  sharpening), run in the background after a recording ends.

**Everything else**
- **Named profiles** to switch between complete set-ups at once, with profile import and settings export.
- **Stream keys encrypted at rest** with Windows DPAPI: they are tied to your Windows account, not
  stored as plain text.
- **12 interface languages**: English, Español, Deutsch, Français, Italiano, Polski, Русский,
  日本語, 简体中文, 繁體中文, Português (Brasil) and **Bahasa Indonesia**.
- **Portable mode.** Put a `settings.json` next to `livox.exe` and the settings stay with it.

## Quick start

1. Download the latest release from
   **[github.com/svnnath/LiVox/releases](https://github.com/svnnath/LiVox/releases)**.
2. Run `livox.exe`. No administrator rights are needed.
3. Add a source to the default scene, for example **Display Capture**.
4. Press **Start Recording**. Or open **Settings › Stream**, choose a service, paste your
   stream key and press **Start Streaming**.

Settings are stored in `%APPDATA%\livox\settings.json`. On the first start LiVox copies the
settings, profiles, fonts and TikTok categories it finds in `%APPDATA%\rustkam` (or, if there is
none, in `%APPDATA%\obs-lite`). The old folder is left unchanged. TikTok sign-ins are not copied:
sign in once again.

## Requirements

- **Windows 10 or Windows 11, 64-bit.**
- **A hardware encoder is recommended**: NVIDIA NVENC, Intel Quick Sync or AMD AMF. Without one,
  LiVox falls back to software encoding, which uses much more CPU. HEVC and AV1 depend on what
  your GPU supports.
- **Microsoft Edge** (preinstalled on Windows) for browser sources. The TikTok LIVE sign-in uses
  Edge by default, or Google Chrome, Brave, Vivaldi, Opera or Chromium when chosen in
  **Settings › Stream › Browser**.
- **FFmpeg (optional)**, only for *Auto post-record upscale*. Put `ffmpeg.exe` next to
  `livox.exe`, add it to `PATH`, or choose it in Settings. LiVox does not ship FFmpeg.

> The codebase also contains Linux code (GStreamer and desktop portals), inherited from upstream.
> This release is built and tested on Windows only. Linux is not supported or packaged yet.

## Building from source

You need [Rust](https://rustup.rs/) 1.95 or newer and the MSVC build tools (Visual Studio Build
Tools with the *Desktop development with C++* workload).

```sh
git clone https://github.com/svnnath/LiVox.git
cd LiVox
cargo build --release
```

The executable is `target\release\livox.exe`. It links the C runtime statically, so it runs on a
fresh Windows install with no extra runtime.

Before sending a change, run:

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

The app icon comes from `assets/icon.png`: `build.rs` scales it down to the window, tray and
`.ico` sizes at build time. To change the logo, replace that file.

An optional per-user MSI installer can be built with [WiX](https://wixtoolset.org/) v6
(`installer/build.ps1`). It installs to `%LOCALAPPDATA%\Programs\livox`.

## Credits & License

LiVox is based on **[RustKam](https://github.com/IbnkbarProject/RustKam)** by IbnkbarProject, which
is itself built on top of **[Obs Lite](https://github.com/25Dark25/ObsLite)** by Darkk
(`25Dark25/ObsLite`), released under the MIT License. Thank you both for the solid foundation:
capture, encoding, recording repair and much of the interface come from those projects. LiVox is an
independent project. It is not affiliated with or endorsed by RustKam, Obs Lite or the OBS Project.

LiVox is released under the [MIT License](LICENSE). The original copyright notices are kept
in `LICENSE`.

Third-party crates keep their own licenses, which can be listed with
[cargo-about](https://github.com/EmbarkStudios/cargo-about) (`cargo about generate about.hbs`).
