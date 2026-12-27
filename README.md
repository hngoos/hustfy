<div align="center">
  <img src="assets/logo.png" width="84" alt="Hustfy logo" />
  <h1>Hustfy</h1>
  <p>Minimalist Windows desktop toolbox in pure Rust — high-speed Download Manager &amp; lossless local File Converter.</p>
  <p>
    <a href="https://github.com/hngoos/hustfy/releases/latest"><img src="https://img.shields.io/github/v/release/hngoos/hustfy?style=flat-square&color=111111" alt="Latest release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-111111?style=flat-square" alt="MIT License" /></a>
    <img src="https://img.shields.io/badge/platform-Windows%20x64-111111?style=flat-square" alt="Windows x64" />
  </p>
</div>

## Download

Get the latest release from the [Releases Page](https://github.com/hngoos/hustfy/releases/latest).

| Edition | File | Notes |
| --- | --- | --- |
| **Installer** | `Hustfy-Setup.exe` | Standard Windows install (no admin required) with Start Menu shortcut & clean uninstall |
| **Portable** | `Hustfy-Portable.zip` | Extract anywhere and run `Hustfy\hustfy.exe` — keeps `data\` and `tools\` inside the folder |

> [!NOTE]
> Hustfy bundles `yt-dlp` and `FFmpeg` directly inside its own `tools\` folder (nothing is installed globally on Windows) and only downloads **public links**. Document layout conversion (`PDF ↔ DOCX`, `PPTX ↔ PDF`, etc.) uses installed Microsoft Office or a 1-click local LibreOffice setup.

## Features

- **Download Manager:** IDM-style dynamic work-stealing multipart HTTP (`Auto / 8 / 16 / 32` threads, stall timeout, auto-retry, persistent resume), Google Drive/Docs/Sheets/Slides & Dropbox links, and `yt-dlp` media downloads (`4K`–`360p` MP4, `MP3`, `M4A`, `WAV`) with live ETA, one-click Copy URL, and `.part` cleanup.
- **Local Converter:** Drag-and-drop files or folders to convert locally with zero uploads — lossless-first `FFmpeg` remux with live `%` progress & cancel, MS Office COM / LibreOffice layout-preserving documents, EXIF-aware images (`PNG`, `JPG`, `WebP`, `AVIF`, `PDF`, ...), spreadsheets, data (`JSON/YAML/TOML/CSV/TSV`), and archives (`ZIP/TAR/TAR.GZ`).
- **Built for Windows:** Pure Rust UI (`iced 0.14` + `tiny-skia`, zero WebView2/Chromium), single-instance guard, system tray with optional Start with Windows, background completion toasts, and in-app auto-updater for both Installer and Portable editions.

## Build

```powershell
.\run.ps1                 # Build & run release binary
cargo test                # Run test suite
.\package.ps1             # Build dist\Hustfy-Setup.exe and dist\Hustfy-Portable.zip
```

## License

Hustfy's source code is licensed under the [MIT License](LICENSE).

**Third-party tools bundled in release packages:**
- [FFmpeg Essentials](https://www.gyan.dev/ffmpeg/builds/) ([ffmpeg.org](https://ffmpeg.org/)) — licensed under **GPL-3.0**.
- [yt-dlp](https://github.com/yt-dlp/yt-dlp) — **Unlicense** (public domain).
