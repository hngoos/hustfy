# Hustfy (Pure Rust Desktop)

Minimalist, monochrome Windows desktop toolbox built in **100% pure Rust** (`iced 0.14` + `tiny-skia` CPU renderer + `tray-icon`), with zero WebView2/Chromium and zero GPU driver overhead.

## Features
- **Download Manager:** IDM-style dynamic work-stealing HTTP downloader (`Auto / 8 / 16 / 32` threads, persistent resume across restarts, max 3 concurrent queue) and universal `yt-dlp` + `FFmpeg` media downloader for public links (with Google Drive/Dropbox direct share rewriting and optional Playlist toggle). Private/login-required links are rejected cleanly without touching browser cookies.
- **Local File Converter:** Drag-and-drop or pick files to convert locally with maximum quality preservation:
  - **Rust Native:** Lossless images (WebP lossless, PNG, BMP, TIFF, ICO, GIF, QOI, TGA), JPEG Q95, Image → PDF (Q95), Data/Spreadsheets (JSON/YAML/TOML/CSV/TSV/XLSX), Archives (ZIP/TAR/TAR.GZ), simple text docs (TXT/MD/HTML/EPUB extraction).
  - **MS Office COM / LibreOffice:** Native layout-preserving document conversions (`PDF ↔ DOCX`, `DOC ↔ DOCX`, `DOC/DOCX/RTF/ODT → PDF`, `PPT/PPTX/ODP → PDF`, `PPT ↔ PPTX`, `XLS/XLSX/ODS → PDF`).
  - **FFmpeg:** Lossless-first video container remux (`-c copy`, automatic CRF 18 fallback) and lossless/high-bitrate audio extraction (`WAV`, `FLAC`, stream-copy `M4A/AAC`, `MP3 V0`, `Opus 192k`, `Vorbis Q8`).
  - Saves beside source file by default (never overwrites original) or to a custom output folder.
- **Self-Contained Tools & Clean Uninstall:** Any helper binary installed by Hustfy (`yt-dlp`, `FFmpeg`, optional portable `LibreOffice`) is stored inside Hustfy's own `tools\` folder (never installed system-wide via WinGet). Config and download resume metadata stay in `data\` when running as a packaged/portable install.
- **In-App Auto-Updater:** Checks `https://api.github.com/repos/hngoos/hustfy/releases/latest` silently on startup (or manually via `v1.0.0 · Check update` in the sidebar), downloads the verified `Hustfy-Setup.exe` release asset, upgrades in place, and relaunches Hustfy automatically.
- **System Tray:** Closing the window (`X`) hides Hustfy to the Windows System Tray and trims its working set; left-click the `H` tray icon to restore, or right-click for `Quit`.

## Build, Run & Package
```powershell
.\run.ps1                 # Launch release binary (builds automatically if missing)
.\run.ps1 --build         # Rebuild release binary and launch
.\run.ps1 --debug         # Debug build and launch
cargo test                # Run unit tests
.\package.ps1             # Build self-contained dist\Hustfy-Setup.exe (requires Inno Setup 6)
```

Double-click `dist\Hustfy-Setup.exe` to install Hustfy like a normal Windows app (default `%LOCALAPPDATA%\Programs\Hustfy`, no admin prompt). Everything (`hustfy.exe`, `tools\ffmpeg\ffmpeg.exe`, `tools\yt-dlp\yt-dlp.exe`, `data\`) lives inside that single folder. To remove Hustfy completely (including `tools\`, `data\`, shortcuts, registry entry, and temp folders while keeping your downloaded files in `Downloads\Hustfy`), uninstall from **Windows Settings → Installed Apps**.
