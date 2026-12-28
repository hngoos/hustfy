use super::{
    encode_image_bytes, image_output_path, load_image_oriented, make_preview, parse_hex_color,
    pdf_gif::images_to_pdf, pdf_gif::PdfPageMode, save_image_format, source_stem, PreviewBitmap,
    CREATE_NO_WINDOW,
};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine;
use color_quant::NeuQuant;
use image::imageops::FilterType;
use image::{DynamicImage, Rgba, RgbaImage};
use qrcode::render::svg;
use qrcode::QrCode;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use url::Url;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base64Format {
    Raw,
    DataUrl,
    HtmlImg,
    CssBg,
}

impl Base64Format {
    pub const ALL: &'static [Base64Format] = &[
        Self::DataUrl,
        Self::Raw,
        Self::HtmlImg,
        Self::CssBg,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Raw => "Raw Base64",
            Self::DataUrl => "Data URL",
            Self::HtmlImg => "HTML <img>",
            Self::CssBg => "CSS background-image",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SampledColor {
    pub rgb: [u8; 3],
    pub hex: String,
    pub hsl: (u16, u8, u8),
    pub contrast_white: f32,
    pub contrast_black: f32,
}

pub fn rasterize_svg_to_image(svg_bytes: &[u8], min_edge: u32) -> Result<DynamicImage, String> {
    let mut opt = usvg::Options::default();
    opt.fontdb_mut().load_system_fonts();
    let tree = usvg::Tree::from_data(svg_bytes, &opt)
        .map_err(|e| format!("Failed to parse SVG: {}", e))?;
    let size = tree.size();
    let base_w = size.width().max(1.0);
    let base_h = size.height().max(1.0);
    let max_dim = base_w.max(base_h);
    let scale = if max_dim < min_edge as f32 {
        (min_edge as f32 / max_dim).clamp(1.0, 16.0)
    } else if max_dim > 4096.0 {
        4096.0 / max_dim
    } else {
        1.0
    };
    let px_w = (base_w * scale).round().clamp(1.0, 4096.0) as u32;
    let px_h = (base_h * scale).round().clamp(1.0, 4096.0) as u32;

    let mut pixmap = tiny_skia::Pixmap::new(px_w, px_h)
        .ok_or_else(|| "Failed to allocate SVG raster buffer".to_string())?;
    let transform = tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // tiny-skia outputs premultiplied RGBA; convert back to straight RGBA.
    let mut raw = pixmap.take();
    for px in raw.chunks_exact_mut(4) {
        let a = px[3];
        if a > 0 && a < 255 {
            let af = a as f32 / 255.0;
            px[0] = (px[0] as f32 / af).round().clamp(0.0, 255.0) as u8;
            px[1] = (px[1] as f32 / af).round().clamp(0.0, 255.0) as u8;
            px[2] = (px[2] as f32 / af).round().clamp(0.0, 255.0) as u8;
        }
    }
    let img = RgbaImage::from_raw(px_w, px_h, raw)
        .ok_or_else(|| "SVG raster buffer mismatch".to_string())?;
    Ok(DynamicImage::ImageRgba8(img))
}

pub fn raster_to_svg(
    input: &Path,
    out_dir: &Path,
    color_mode: bool,
    detail: u8,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut cfg = if color_mode {
        vtracer::Config::default()
    } else {
        let mut c = vtracer::Config::default();
        c.clustering = vtracer::Clustering::Binary;
        c
    };
    cfg.filter_speckle = (12 - detail.clamp(1, 10) as usize).max(1);
    cfg.corner_threshold = 60;
    cfg.length_threshold = 4.0;
    cfg.splice_threshold = 45;

    let color_img = vtracer::ColorImage {
        pixels: rgba.into_raw(),
        width: w as usize,
        height: h as usize,
    };
    let svg_str = cfg
        .build()
        .map_err(|e| format!("SVG trace init failed: {}", e))?
        .to_svg(&color_img)
        .map_err(|e| format!("SVG trace failed: {}", e))?;
    let out_path = image_output_path(out_dir, &source_stem(input), "vector", "svg");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    fs::write(&out_path, svg_str).map_err(|e| e.to_string())?;
    Ok(out_path)
}

pub fn generate_qr_code(
    content: &str,
    out_dir: &Path,
    fg_hex: &str,
    bg_hex: &str,
    size_px: u32,
    out_ext: &str,
) -> Result<(PathBuf, PreviewBitmap), String> {
    let data = content.trim();
    if data.is_empty() {
        return Err("Enter text or a URL for the QR code".into());
    }
    let code = QrCode::new(data.as_bytes()).map_err(|e| format!("QR encoding failed: {}", e))?;
    let fg = parse_hex_color(fg_hex, [17, 17, 17]);
    let bg = parse_hex_color(bg_hex, [255, 255, 255]);
    let fg_str = format!("#{:02x}{:02x}{:02x}", fg[0], fg[1], fg[2]);
    let bg_str = format!("#{:02x}{:02x}{:02x}", bg[0], bg[1], bg[2]);
    let target_px = size_px.clamp(128, 2048);

    let svg_markup = code
        .render::<svg::Color<'_>>()
        .min_dimensions(target_px, target_px)
        .dark_color(svg::Color(&fg_str))
        .light_color(svg::Color(&bg_str))
        .quiet_zone(true)
        .build();

    let raster = rasterize_svg_to_image(svg_markup.as_bytes(), target_px)?;
    let preview = make_preview(&raster, 512);
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let out_path = image_output_path(out_dir, "qrcode", "", &ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    match ext.as_str() {
        "svg" => {
            fs::write(&out_path, svg_markup.as_bytes()).map_err(|e| e.to_string())?;
        }
        "pdf" => {
            let tmp_png = std::env::temp_dir().join(format!("hustfy-qr-{}.png", Uuid::new_v4()));
            save_image_format(&raster, &tmp_png, "png", 100)?;
            let pdf_res = images_to_pdf(&[tmp_png.clone()], out_dir, PdfPageMode::Fit, 24.0);
            let _ = fs::remove_file(&tmp_png);
            let built_pdf = pdf_res?;
            let _ = fs::rename(&built_pdf, &out_path).or_else(|_| {
                fs::copy(&built_pdf, &out_path).map(|_| {
                    let _ = fs::remove_file(&built_pdf);
                })
            });
        }
        _ => {
            save_image_format(&raster, &out_path, &ext, 95)?;
        }
    }
    Ok((out_path, preview))
}

pub fn encode_image_base64(input: &Path, fmt: Base64Format) -> Result<String, String> {
    let bytes = fs::read(input).map_err(|e| format!("Failed to read image: {}", e))?;
    let ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "png".into());
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "tiff" | "tif" => "image/tiff",
        _ => "image/png",
    };
    let b64 = B64_STD.encode(&bytes);
    Ok(match fmt {
        Base64Format::Raw => b64,
        Base64Format::DataUrl => format!("data:{};base64,{}", mime, b64),
        Base64Format::HtmlImg => format!("<img src=\"data:{};base64,{}\" alt=\"image\" />", mime, b64),
        Base64Format::CssBg => format!("background-image: url(\"data:{};base64,{}\");", mime, b64),
    })
}

pub fn decode_base64_to_image(raw: &str, out_dir: &Path) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Paste a Base64 string or data URL first".into());
    }
    let (hint_ext, payload) = if let Some(comma) = trimmed.find(',') {
        let header = trimmed[..comma].to_ascii_lowercase();
        let ext = if header.contains("image/jpeg") || header.contains("image/jpg") {
            Some("jpg")
        } else if header.contains("image/webp") {
            Some("webp")
        } else if header.contains("image/svg+xml") {
            Some("svg")
        } else if header.contains("image/gif") {
            Some("gif")
        } else if header.contains("image/bmp") {
            Some("bmp")
        } else if header.contains("image/png") {
            Some("png")
        } else {
            None
        };
        (ext, &trimmed[comma + 1..])
    } else {
        (None, trimmed)
    };

    let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = B64_STD
        .decode(clean.as_bytes())
        .map_err(|e| format!("Invalid Base64 data: {}", e))?;
    if bytes.is_empty() {
        return Err("Decoded Base64 data is empty".into());
    }

    let ext = hint_ext.unwrap_or_else(|| {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "png"
        } else if bytes.starts_with(b"\xFF\xD8\xFF") {
            "jpg"
        } else if bytes.starts_with(b"GIF8") {
            "gif"
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            "webp"
        } else if bytes.starts_with(b"BM") {
            "bmp"
        } else if bytes.windows(4).take(64).any(|w| w == b"<svg") {
            "svg"
        } else {
            "png"
        }
    });

    let out_path = image_output_path(out_dir, "decoded", "", ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    fs::write(&out_path, &bytes).map_err(|e| e.to_string())?;
    Ok(out_path)
}

fn square_pad_image(img: &DynamicImage, side: u32) -> RgbaImage {
    let mut canvas = RgbaImage::from_pixel(side, side, Rgba([0, 0, 0, 0]));
    let resized = img.resize(side, side, FilterType::Lanczos3).to_rgba8();
    let ox = ((side - resized.width()) / 2) as i64;
    let oy = ((side - resized.height()) / 2) as i64;
    image::imageops::overlay(&mut canvas, &resized, ox, oy);
    canvas
}

fn build_multi_res_ico(img: &DynamicImage, sizes: &[u32]) -> Result<Vec<u8>, String> {
    let mut png_blobs = Vec::with_capacity(sizes.len());
    for &s in sizes {
        let sq = DynamicImage::ImageRgba8(square_pad_image(img, s));
        let blob = encode_image_bytes(&sq, "png", 100)?;
        png_blobs.push((s, blob));
    }

    let mut ico = Vec::new();
    // ICONDIR header: reserved=0, type=1 (ICO), count
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&(png_blobs.len() as u16).to_le_bytes());

    let mut offset = 6u32 + (png_blobs.len() as u32) * 16;
    for (s, blob) in &png_blobs {
        let dim_byte = if *s >= 256 { 0u8 } else { *s as u8 };
        ico.push(dim_byte);
        ico.push(dim_byte);
        ico.push(0); // color count
        ico.push(0); // reserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // bpp
        ico.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += blob.len() as u32;
    }
    for (_, blob) in png_blobs {
        ico.extend_from_slice(&blob);
    }
    Ok(ico)
}

pub fn generate_favicon_ico(
    input: &Path,
    out_dir: &Path,
    include_web_pack: bool,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let ico_bytes = build_multi_res_ico(&img, &[16, 32, 48, 64, 128, 256])?;
    if !include_web_pack {
        let out_path = image_output_path(out_dir, "favicon", "", "ico");
        fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
        fs::write(&out_path, ico_bytes).map_err(|e| e.to_string())?;
        return Ok(out_path);
    }

    let mut entries = vec![("favicon.ico".to_string(), ico_bytes)];
    for (name, sz) in [
        ("favicon-16x16.png", 16),
        ("favicon-32x32.png", 32),
        ("apple-touch-icon.png", 180),
        ("android-chrome-192x192.png", 192),
        ("android-chrome-512x512.png", 512),
    ] {
        let sq = DynamicImage::ImageRgba8(square_pad_image(&img, sz));
        entries.push((name.into(), encode_image_bytes(&sq, "png", 100)?));
    }
    let manifest = r##"{
  "name": "App",
  "short_name": "App",
  "icons": [
    { "src": "/android-chrome-192x192.png", "sizes": "192x192", "type": "image/png" },
    { "src": "/android-chrome-512x512.png", "sizes": "512x512", "type": "image/png" }
  ],
  "theme_color": "#ffffff",
  "background_color": "#ffffff",
  "display": "standalone"
}"##;
    entries.push(("site.webmanifest".into(), manifest.as_bytes().to_vec()));
    let out_zip = image_output_path(out_dir, &source_stem(input), "favicons", "zip");
    super::create_zip_from_entries(&out_zip, entries)?;
    Ok(out_zip)
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (u16, u8, u8) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let l = (max + min) / 2.0;
    let (h, s) = if d < 1e-5 {
        (0.0, 0.0)
    } else {
        let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
        let h = if (max - rf).abs() < 1e-5 {
            ((gf - bf) / d + if gf < bf { 6.0 } else { 0.0 }) * 60.0
        } else if (max - gf).abs() < 1e-5 {
            ((bf - rf) / d + 2.0) * 60.0
        } else {
            ((rf - gf) / d + 4.0) * 60.0
        };
        (h, s)
    };
    (
        h.round().clamp(0.0, 360.0) as u16,
        (s * 100.0).round().clamp(0.0, 100.0) as u8,
        (l * 100.0).round().clamp(0.0, 100.0) as u8,
    )
}

fn relative_luminance(rgb: [u8; 3]) -> f32 {
    let lin = |c: u8| -> f32 {
        let s = c as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2])
}

pub fn wcag_contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn sample_color_at(img: &DynamicImage, norm_x: f32, norm_y: f32) -> SampledColor {
    let rgba = img.to_rgba8();
    let x = ((norm_x.clamp(0.0, 0.9999)) * rgba.width() as f32) as u32;
    let y = ((norm_y.clamp(0.0, 0.9999)) * rgba.height() as f32) as u32;
    let px = rgba.get_pixel(x.min(rgba.width().saturating_sub(1)), y.min(rgba.height().saturating_sub(1)));
    let rgb = [px[0], px[1], px[2]];
    SampledColor {
        rgb,
        hex: format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]),
        hsl: rgb_to_hsl(rgb[0], rgb[1], rgb[2]),
        contrast_white: wcag_contrast(rgb, [255, 255, 255]),
        contrast_black: wcag_contrast(rgb, [0, 0, 0]),
    }
}

pub fn extract_dominant_palette(img: &DynamicImage, count: usize) -> Vec<[u8; 3]> {
    let thumb = img.resize(128, 128, FilterType::Triangle).to_rgba8();
    let n = count.clamp(2, 12);
    let nq = NeuQuant::new(10, n, thumb.as_raw());
    let map = nq.color_map_rgba();
    let mut out = Vec::new();
    for c in map.chunks_exact(4) {
        let rgb = [c[0], c[1], c[2]];
        if !out.contains(&rgb) {
            out.push(rgb);
        }
    }
    out
}

pub fn compare_images_diff(img_a: &DynamicImage, img_b: &DynamicImage) -> (PreviewBitmap, f32) {
    let preview_a = img_a.resize(640, 640, FilterType::Triangle).to_rgba8();
    let (w, h) = preview_a.dimensions();
    let preview_b = img_b
        .resize_exact(w, h, FilterType::Triangle)
        .to_rgba8();

    let mut diff_rgba = vec![0u8; (w * h * 4) as usize];
    let mut sum_err = 0.0f64;
    for y in 0..h {
        for x in 0..w {
            let pa = preview_a.get_pixel(x, y).0;
            let pb = preview_b.get_pixel(x, y).0;
            let dr = (pa[0] as i32 - pb[0] as i32).abs() as f32;
            let dg = (pa[1] as i32 - pb[1] as i32).abs() as f32;
            let db = (pa[2] as i32 - pb[2] as i32).abs() as f32;
            let mag = (dr + dg + db) / (3.0 * 255.0);
            sum_err += mag as f64;
            let idx = ((y * w + x) * 4) as usize;
            if mag < 0.02 {
                // Dim grayscale for matching pixels.
                let l = ((0.2126 * pa[0] as f32 + 0.7152 * pa[1] as f32 + 0.0722 * pa[2] as f32)
                    * 0.35)
                    .round() as u8;
                diff_rgba[idx] = l;
                diff_rgba[idx + 1] = l;
                diff_rgba[idx + 2] = l;
            } else {
                // Red-orange intensity heatmap for differing pixels.
                let boost = (mag * 3.0).clamp(0.25, 1.0);
                diff_rgba[idx] = (255.0 * boost).round() as u8;
                diff_rgba[idx + 1] = (140.0 * (1.0 - boost)).round() as u8;
                diff_rgba[idx + 2] = 30;
            }
            diff_rgba[idx + 3] = 255;
        }
    }
    let total = (w as f64) * (h as f64);
    let similarity = ((1.0 - (sum_err / total.max(1.0))) * 100.0).clamp(0.0, 100.0) as f32;
    (
        PreviewBitmap {
            width: w,
            height: h,
            orig_width: img_a.width(),
            orig_height: img_a.height(),
            rgba: diff_rgba,
        },
        similarity,
    )
}

pub fn find_chromium_browser() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"),
        PathBuf::from(r"C:\Program Files\Vivaldi\Application\vivaldi.exe"),
        PathBuf::from(r"C:\Program Files\Chromium\Application\chrome.exe"),
    ];
    if let Some(la) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        candidates.push(la.join(r"Google\Chrome\Application\chrome.exe"));
        candidates.push(la.join(r"Microsoft\Edge\Application\msedge.exe"));
        candidates.push(la.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
        candidates.push(la.join(r"Vivaldi\Application\vivaldi.exe"));
        candidates.push(la.join(r"Chromium\Application\chrome.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub fn capture_url_to_image(
    raw_url: &str,
    out_dir: &Path,
    width: u32,
    height: u32,
    full_page: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let trimmed = raw_url.trim();
    let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{}", trimmed)
    };
    let parsed = Url::parse(&normalized).map_err(|e| format!("Invalid URL: {}", e))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Only public http:// or https:// URLs are supported".into());
    }
    let browser = find_chromium_browser()
        .ok_or_else(|| "No Chromium browser (Edge, Chrome, or Brave) found on this PC".to_string())?;

    let w = width.clamp(320, 3840);
    let h = if full_page {
        height.clamp(240, 4096).max(2400)
    } else {
        height.clamp(240, 2160)
    };
    let ext = out_ext.trim_start_matches('.').to_ascii_lowercase();
    let host_stem: String = parsed
        .host_str()
        .unwrap_or("page")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
        .collect();
    let tmp_profile = std::env::temp_dir().join(format!("hustfy-shot-prof-{}", Uuid::new_v4()));
    let tmp_png = std::env::temp_dir().join(format!("hustfy-shot-{}.png", Uuid::new_v4()));
    let _ = fs::create_dir_all(&tmp_profile);

    let out_path = image_output_path(out_dir, &host_stem, "capture", &ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    let mut cmd = std::process::Command::new(&browser);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args([
        "--headless=new",
        "--disable-gpu",
        "--no-first-run",
        "--no-default-browser-check",
        "--hide-scrollbars",
    ])
    .arg(format!("--user-data-dir={}", tmp_profile.display()))
    .arg(format!("--window-size={},{}", w, h));
    if ext == "pdf" {
        cmd.arg(format!("--print-to-pdf={}", out_path.display()));
    } else {
        cmd.arg(format!("--screenshot={}", tmp_png.display()));
    }
    cmd.arg(parsed.as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start headless browser: {}", e))?;
    let deadline = Instant::now() + Duration::from_secs(35);
    let ok = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(_) => break false,
        }
    };

    let _ = fs::remove_dir_all(&tmp_profile);
    if !ok {
        let _ = fs::remove_file(&tmp_png);
        return Err("Headless browser capture failed or timed out".into());
    }

    if ext == "pdf" {
        let _ = fs::remove_file(&tmp_png);
        if out_path.is_file() {
            return Ok(out_path);
        }
        return Err("Browser did not write a PDF output".into());
    }
    if !tmp_png.is_file() {
        return Err("Browser did not capture a screenshot".into());
    }
    if ext == "png" {
        let move_res = fs::rename(&tmp_png, &out_path).or_else(|_| {
            fs::copy(&tmp_png, &out_path).map(|_| {
                let _ = fs::remove_file(&tmp_png);
            })
        });
        move_res.map_err(|e| e.to_string())?;
    } else {
        let img = load_image_oriented(&tmp_png)?;
        save_image_format(&img, &out_path, &ext, 95)?;
        let _ = fs::remove_file(&tmp_png);
    }
    Ok(out_path)
}
