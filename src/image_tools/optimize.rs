use super::{
    encode_image_bytes, image_output_path, load_image_oriented, save_image_format, save_image_hq,
    source_stem, CREATE_NO_WINDOW,
};
use color_quant::NeuQuant;
use image::codecs::gif::GifDecoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, RgbaImage};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct OptimizeResult {
    pub output_path: PathBuf,
    pub original_bytes: u64,
    pub output_bytes: u64,
    pub detail: String,
}

impl OptimizeResult {
    pub fn saved_percent(&self) -> f32 {
        if self.original_bytes == 0 {
            return 0.0;
        }
        ((self.original_bytes as f64 - self.output_bytes as f64) / self.original_bytes as f64
            * 100.0) as f32
    }
}

fn encode_quantized_png(img: &DynamicImage, colors: usize) -> Result<Vec<u8>, String> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut raw = rgba.into_raw();
    let px_count = (w as usize).saturating_mul(h as usize);
    let sample_fac = (px_count / 256).clamp(1, 10) as i32;
    let nq = NeuQuant::new(sample_fac, colors.clamp(16, 256), &raw);
    let palette = nq.color_map_rgba();
    let mut indices = Vec::with_capacity((w as usize) * (h as usize));
    for px in raw.as_chunks_mut::<4>().0 {
        let idx = nq.index_of(px);
        indices.push(idx as u8);
    }

    let mut out = Vec::new();
    let mut rgb_pal = Vec::with_capacity(palette.len() / 4 * 3);
    let mut trns = Vec::with_capacity(palette.len() / 4);
    let mut has_alpha = false;
    for chunk in palette.as_chunks::<4>().0 {
        rgb_pal.extend_from_slice(&chunk[..3]);
        trns.push(chunk[3]);
        if chunk[3] < 255 {
            has_alpha = true;
        }
    }

    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::High);
        enc.set_palette(rgb_pal);
        if has_alpha {
            enc.set_trns(trns);
        }
        let mut writer = enc
            .write_header()
            .map_err(|e| format!("PNG palette header error: {}", e))?;
        writer
            .write_image_data(&indices)
            .map_err(|e| format!("PNG palette write error: {}", e))?;
    }
    Ok(out)
}

fn read_exif_orientation(path: &Path) -> Orientation {
    ImageReader::open(path)
        .ok()
        .and_then(|r| r.with_guessed_format().ok())
        .and_then(|r| r.into_decoder().ok())
        .and_then(|mut d| d.orientation().ok())
        .unwrap_or(Orientation::NoTransforms)
}

fn try_save_webp_lossy_ffmpeg(img: &DynamicImage, out_path: &Path, quality: u8) -> bool {
    let Some(ffmpeg) = crate::state::find_binary("ffmpeg") else {
        return false;
    };
    let tmp_png = std::env::temp_dir().join(format!("hustfy-webp-{}.png", Uuid::new_v4()));
    let Ok(png_bytes) = encode_image_bytes(img, "png", 100) else {
        return false;
    };
    if fs::write(&tmp_png, png_bytes).is_err() {
        return false;
    }
    let q = quality.clamp(10, 99).to_string();
    let mut cmd = std::process::Command::new(&ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-y", "-i"])
        .arg(&tmp_png)
        .args(["-c:v", "libwebp", "-quality", &q])
        .arg(out_path);
    let ok = crate::state::run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(60),
        "FFmpeg WebP",
    )
    .map(|out| out.status.success())
    .unwrap_or(false)
        && out_path.is_file();
    let _ = fs::remove_file(&tmp_png);
    ok
}

pub fn compress_image(
    input: &Path,
    out_dir: &Path,
    format_override: Option<&str>,
    quality: u8,
) -> Result<OptimizeResult, String> {
    let orig_bytes = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    let orient = read_exif_orientation(input);
    let img = load_image_oriented(input)?;
    let src_ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "jpg".into());
    let norm_src = match src_ext.as_str() {
        "jpeg" => "jpg",
        other => other,
    };
    let target_ext = match format_override {
        Some(f) if !f.is_empty() && f != "original" => f.to_ascii_lowercase(),
        _ => match src_ext.as_str() {
            "jpg" | "jpeg" => "jpg".into(),
            "png" => "png".into(),
            "webp" => "webp".into(),
            _ => "jpg".into(),
        },
    };
    let out_path = image_output_path(out_dir, &source_stem(input), "compressed", &target_ext);
    let q = quality.clamp(10, 100);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    let mut detail = if target_ext == "png" && q < 85 {
        let colors = ((q as f32 / 84.0) * 240.0).round().clamp(16.0, 256.0) as usize;
        let bytes = encode_quantized_png(&img, colors)?;
        let lossless = encode_image_bytes(&img, "png", 100)?;
        let (chosen, lbl) = if bytes.len() < lossless.len() {
            (bytes, format!("PNG {} colors", colors))
        } else {
            (lossless, "PNG Lossless".into())
        };
        fs::write(&out_path, chosen).map_err(|e| e.to_string())?;
        lbl
    } else if target_ext == "png" {
        let rgba = img.to_rgba8();
        let has_alpha = rgba.pixels().any(|p| p[3] < 255);
        let bytes = if !has_alpha {
            let rgb = img.to_rgb8();
            let (w, h) = rgb.dimensions();
            let mut buf = Vec::new();
            let enc = PngEncoder::new_with_quality(
                &mut buf,
                CompressionType::Best,
                PngFilter::Adaptive,
            );
            enc.write_image(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
                .map_err(|e| format!("PNG encode failed: {}", e))?;
            buf
        } else {
            encode_image_bytes(&img, "png", 100)?
        };
        fs::write(&out_path, bytes).map_err(|e| e.to_string())?;
        "PNG Lossless".into()
    } else if target_ext == "webp" {
        if q < 100 && try_save_webp_lossy_ffmpeg(&img, &out_path, q) {
            format!("WEBP Q{}", q)
        } else {
            let bytes = encode_image_bytes(&img, "webp", 100)?;
            fs::write(&out_path, bytes).map_err(|e| e.to_string())?;
            if q < 100 {
                "WEBP Lossless (no FFmpeg)".into()
            } else {
                "WEBP Lossless".into()
            }
        }
    } else {
        save_image_format(&img, &out_path, &target_ext, q)?;
        format!("{} Q{}", target_ext.to_uppercase(), q)
    };
    let mut out_bytes = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    let same_fmt = norm_src == target_ext;
    if same_fmt && orient == Orientation::NoTransforms && orig_bytes > 0 && out_bytes >= orig_bytes {
        fs::copy(input, &out_path).map_err(|e| e.to_string())?;
        out_bytes = orig_bytes;
        detail = "Kept original (already optimal)".into();
    }
    Ok(OptimizeResult {
        output_path: out_path,
        original_bytes: orig_bytes,
        output_bytes: out_bytes,
        detail,
    })
}

pub fn reduce_jpg_to_kb(
    input: &Path,
    out_dir: &Path,
    target_kb: u32,
) -> Result<OptimizeResult, String> {
    let orig_bytes = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    let safe_kb = target_kb.max(5);
    let target_bytes = (safe_kb as usize) * 1024;
    let out_path = image_output_path(out_dir, &source_stem(input), &format!("{}kb", safe_kb), "jpg");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    let src_ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(src_ext.as_str(), "jpg" | "jpeg")
        && read_exif_orientation(input) == Orientation::NoTransforms
        && orig_bytes > 0
        && orig_bytes <= target_bytes as u64
    {
        fs::copy(input, &out_path).map_err(|e| e.to_string())?;
        let dims = image::image_dimensions(input).unwrap_or((0, 0));
        return Ok(OptimizeResult {
            output_path: out_path,
            original_bytes: orig_bytes,
            output_bytes: orig_bytes,
            detail: format!("Kept original · {}×{}", dims.0, dims.1),
        });
    }

    let orig_img = load_image_oriented(input)?;
    let mut best_bytes: Option<(Vec<u8>, u8, u32, u32)> = None;
    for scale_step in 0..30 {
        let img = if scale_step == 0 {
            orig_img.clone()
        } else {
            let factor = 0.85_f32.powi(scale_step);
            let nw = ((orig_img.width() as f32) * factor).round().max(32.0) as u32;
            let nh = ((orig_img.height() as f32) * factor).round().max(32.0) as u32;
            orig_img.resize_exact(nw, nh, FilterType::Lanczos3)
        };
        let mut lo = 12u8;
        let mut hi = 95u8;
        let mut fit: Option<(Vec<u8>, u8)> = None;

        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let bytes = encode_image_bytes(&img, "jpg", mid)?;
            if bytes.len() <= target_bytes {
                fit = Some((bytes, mid));
                if mid == 95 {
                    break;
                }
                lo = mid.saturating_add(1);
            } else if mid <= 12 {
                break;
            } else {
                hi = mid - 1;
            }
        }

        if let Some((bytes, q)) = fit {
            best_bytes = Some((bytes, q, img.width(), img.height()));
            break;
        }

        let fallback = encode_image_bytes(&img, "jpg", 12)?;
        best_bytes = Some((fallback, 12, img.width(), img.height()));
        if img.width() <= 32 && img.height() <= 32 {
            break;
        }
    }

    let (bytes, q, w, h) = best_bytes.ok_or_else(|| "Failed to compress JPG".to_string())?;
    fs::write(&out_path, &bytes).map_err(|e| e.to_string())?;
    let detail = if bytes.len() > target_bytes {
        format!("Q{} · {}×{} (min reached)", q, w, h)
    } else {
        format!("Q{} · {}×{}", q, w, h)
    };
    Ok(OptimizeResult {
        output_path: out_path,
        original_bytes: orig_bytes,
        output_bytes: bytes.len() as u64,
        detail,
    })
}

pub fn compress_gif(
    input: &Path,
    out_dir: &Path,
    max_colors: u16,
    scale_pct: u8,
) -> Result<OptimizeResult, String> {
    let orig_bytes = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    let safe_colors = max_colors.clamp(8, 256);
    let safe_scale = scale_pct.clamp(20, 100);
    let out_path = image_output_path(out_dir, &source_stem(input), "compressed", "gif");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    // Prefer FFmpeg diff palettegen/paletteuse when available for cleaner dithering & smaller output.
    if let Some(ffmpeg) = crate::state::find_binary("ffmpeg") {
        let vf = if safe_scale < 100 {
            format!(
                "scale='max(2,trunc(iw*{}/100/2)*2)':-1:flags=lanczos,split[s0][s1];[s0]palettegen=max_colors={}:stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
                safe_scale, safe_colors
            )
        } else {
            format!(
                "split[s0][s1];[s0]palettegen=max_colors={}:stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a",
                safe_colors
            )
        };
        let mut cmd = std::process::Command::new(&ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-y", "-i"])
            .arg(input)
            .args(["-vf", &vf])
            .arg(&out_path);
        let ok = crate::state::run_command_with_timeout(
            &mut cmd,
            std::time::Duration::from_secs(180),
            "FFmpeg GIF compress",
        )
        .map(|out| out.status.success())
        .unwrap_or(false)
            && out_path.is_file();
        if ok {
            let out_bytes = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            let dims = image::image_dimensions(&out_path).unwrap_or((0, 0));
            return Ok(OptimizeResult {
                output_path: out_path,
                original_bytes: orig_bytes,
                output_bytes: out_bytes,
                detail: format!("{} colors · {}×{} (FFmpeg)", safe_colors, dims.0, dims.1),
            });
        }
        let _ = fs::remove_file(&out_path);
    }

    let file = File::open(input).map_err(|e| format!("Failed to open GIF: {}", e))?;
    let decoder = GifDecoder::new(BufReader::new(file))
        .map_err(|e| format!("Invalid GIF file: {}", e))?;
    let mut frames_iter = decoder.into_frames();
    let first_frame = frames_iter
        .next()
        .ok_or_else(|| "GIF contains no frames".to_string())?
        .map_err(|e| format!("Failed to decode GIF frame: {}", e))?;

    let scale = (safe_scale as f32) / 100.0;
    let first_buf = first_frame.buffer();
    let out_w = ((first_buf.width() as f32 * scale).round().max(1.0) as u32).min(u16::MAX as u32) as u16;
    let out_h = ((first_buf.height() as f32 * scale).round().max(1.0) as u32).min(u16::MAX as u32) as u16;

    // Speed 1..=30: fewer colors uses faster quantization for smaller palette.
    let speed = if safe_colors <= 64 {
        20
    } else if safe_colors <= 128 {
        15
    } else {
        10
    };

    let mut out_file = File::create(&out_path).map_err(|e| e.to_string())?;
    let mut encoder = gif::Encoder::new(&mut out_file, out_w, out_h, &[])
        .map_err(|e| format!("Failed to init GIF encoder: {}", e))?;
    if let Err(e) = encoder.set_repeat(gif::Repeat::Infinite) {
        drop(encoder);
        let _ = fs::remove_file(&out_path);
        return Err(e.to_string());
    }

    let mut frame_count = 0usize;
    let stream_res = (|| -> Result<(), String> {
        for frame_res in std::iter::once(Ok(first_frame)).chain(frames_iter) {
            let frame = frame_res.map_err(|e| format!("Failed to decode GIF frame: {}", e))?;
            let (num, den) = frame.delay().numer_denom_ms();
            let delay_ms = num.checked_div(den).unwrap_or(100);
            let delay_cs = ((delay_ms as f32) / 10.0).round().max(2.0) as u16;
            let raw_buf = frame.into_buffer();
            let has_alpha = raw_buf.pixels().any(|p| p[3] < 128);
            let rgba: RgbaImage = if scale < 0.999 {
                let filt = if has_alpha {
                    FilterType::Triangle
                } else {
                    FilterType::Lanczos3
                };
                DynamicImage::ImageRgba8(raw_buf)
                    .resize_exact(out_w as u32, out_h as u32, filt)
                    .to_rgba8()
            } else {
                raw_buf
            };
            // Single-pass NeuQuant into palette indices, reserving an index for alpha < 128.
            let mut opaque_rgba = Vec::new();
            for px in rgba.pixels() {
                if px[3] >= 128 {
                    opaque_rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            let max_opaque = if has_alpha {
                (safe_colors as usize).clamp(2, 255)
            } else {
                (safe_colors as usize).clamp(8, 256)
            };
            let mut gf = if opaque_rgba.is_empty() {
                let indices = vec![0u8; (out_w as usize) * (out_h as usize)];
                gif::Frame::from_palette_pixels(out_w, out_h, indices, vec![0, 0, 0], Some(0))
            } else {
                let opaque_count = opaque_rgba.len() / 4;
                let sample_fac = (opaque_count / 256).clamp(1, speed.max(1) as usize) as i32;
                let nq = NeuQuant::new(sample_fac, max_opaque, &opaque_rgba);
                let pal_rgba = nq.color_map_rgba();
                let mut pal_rgb = Vec::with_capacity(pal_rgba.len() / 4 * 3 + 3);
                for c in pal_rgba.as_chunks::<4>().0 {
                    pal_rgb.extend_from_slice(&c[..3]);
                }
                let trans_idx = if has_alpha {
                    let idx = (pal_rgb.len() / 3) as u8;
                    pal_rgb.extend_from_slice(&[0, 0, 0]);
                    Some(idx)
                } else {
                    None
                };
                let mut indices = Vec::with_capacity((out_w as usize) * (out_h as usize));
                for px in rgba.pixels() {
                    if let Some(ti) = trans_idx {
                        if px[3] < 128 {
                            indices.push(ti);
                            continue;
                        }
                    }
                    indices.push(nq.index_of(&[px[0], px[1], px[2], 255]) as u8);
                }
                gif::Frame::from_palette_pixels(out_w, out_h, indices, pal_rgb, trans_idx)
            };
            gf.delay = delay_cs;
            gf.dispose = gif::DisposalMethod::Background;
            encoder
                .write_frame(&gf)
                .map_err(|e| format!("Failed to write GIF frame: {}", e))?;
            frame_count += 1;
        }
        Ok(())
    })();

    drop(encoder);
    if let Err(e) = stream_res {
        let _ = fs::remove_file(&out_path);
        return Err(e);
    }
    let out_bytes = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    Ok(OptimizeResult {
        output_path: out_path,
        original_bytes: orig_bytes,
        output_bytes: out_bytes,
        detail: format!("{} frames · {}×{}", frame_count, out_w, out_h),
    })
}

fn strip_xml_blocks(input: &str, open_tag: &str, close_tag: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(open_tag) {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        if let Some(end) = after.find(close_tag) {
            rest = &after[end + close_tag.len()..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn minify_svg_markup(raw: &str) -> String {
    let mut s = strip_xml_blocks(raw, "<!--", "-->");
    for tag in ["metadata", "title", "desc"] {
        let open = format!("<{}", tag);
        let close = format!("</{}>", tag);
        let mut result = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(idx) = rest.find(&open) {
            let after_name = idx + open.len();
            let boundary_ok = rest
                .as_bytes()
                .get(after_name)
                .map(|b| matches!(b, b' ' | b'>' | b'/' | b'\n' | b'\r' | b'\t'))
                .unwrap_or(false);
            if !boundary_ok {
                result.push_str(&rest[..after_name]);
                rest = &rest[after_name..];
                continue;
            }
            result.push_str(&rest[..idx]);
            let tail = &rest[idx..];
            let gt = tail.find('>');
            let self_close = gt
                .and_then(|pos| pos.checked_sub(1).map(|p| (pos, tail.as_bytes()[p] == b'/')))
                .unwrap_or((0, false));
            if self_close.1 {
                rest = &tail[self_close.0 + 1..];
            } else if let Some(end) = tail.find(&close) {
                rest = &tail[end + close.len()..];
            } else {
                result.push_str(tail);
                rest = "";
                break;
            }
        }
        result.push_str(rest);
        s = result;
    }

    // Remove Inkscape/Sodipodi/Adobe editor namespaced attributes like inkscape:label="foo".
    let mut cleaned = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        let rest = &s[i..];
        let is_editor_attr = (rest.starts_with(" inkscape:")
            || rest.starts_with(" sodipodi:")
            || rest.starts_with(" data-name="))
            && cleaned.rfind('<').map(|lt| cleaned.rfind('>').map(|gt| lt > gt).unwrap_or(true)).unwrap_or(false);
        if is_editor_attr {
            if let Some(eq) = rest.find('=') {
                let after_eq = i + eq + 1;
                if let Some(&quote) = bytes.get(after_eq) {
                    if quote == b'"' || quote == b'\'' {
                        if let Some(end_q) = bytes[after_eq + 1..].iter().position(|&b| b == quote) {
                            i = after_eq + 1 + end_q + 1;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        cleaned.push(ch);
        i += ch.len_utf8();
    }

    // Collapse inter-tag whitespace while preserving meaningful spaces inside <text> elements.
    let mut out = String::with_capacity(cleaned.len());
    let mut prev_ws = false;
    let mut in_text_depth = 0usize;
    let mut tag_buf = String::new();
    let mut in_tag = false;
    for ch in cleaned.chars() {
        if ch == '<' {
            if in_text_depth == 0 && out.ends_with(' ') {
                out.pop();
            }
            in_tag = true;
            tag_buf.clear();
            tag_buf.push('<');
            out.push('<');
            prev_ws = false;
            continue;
        }
        if in_tag {
            if ch.is_whitespace() {
                if !prev_ws {
                    tag_buf.push(' ');
                    out.push(' ');
                }
                prev_ws = true;
            } else {
                tag_buf.push(ch);
                out.push(ch);
                prev_ws = false;
                if ch == '>' {
                    in_tag = false;
                    let low = tag_buf.to_ascii_lowercase();
                    if low.starts_with("<text")
                        && low
                            .as_bytes()
                            .get(5)
                            .map(|b| matches!(b, b' ' | b'>' | b'/'))
                            .unwrap_or(false)
                        && !low.ends_with("/>")
                    {
                        in_text_depth += 1;
                    } else if low == "</text>" || low.starts_with("</text ") {
                        in_text_depth = in_text_depth.saturating_sub(1);
                    }
                }
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws && (in_text_depth > 0 || !out.ends_with('>')) {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

pub fn compress_svg(input: &Path, out_dir: &Path) -> Result<OptimizeResult, String> {
    let raw = fs::read_to_string(input).map_err(|e| format!("Failed to read SVG: {}", e))?;
    let orig_bytes = raw.len() as u64;
    let minified = minify_svg_markup(&raw);
    if !minified.contains("<svg") {
        return Err("File does not appear to contain valid <svg> markup".into());
    }
    let out_path = image_output_path(out_dir, &source_stem(input), "min", "svg");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    fs::write(&out_path, minified.as_bytes()).map_err(|e| e.to_string())?;
    let out_bytes = minified.len() as u64;
    Ok(OptimizeResult {
        output_path: out_path,
        original_bytes: orig_bytes,
        output_bytes: out_bytes,
        detail: "Minified SVG".into(),
    })
}

pub fn read_exif_metadata(input: &Path) -> Result<Vec<(String, String)>, String> {
    let mut rows = Vec::new();
    let meta = fs::metadata(input).map_err(|e| format!("Failed to read file metadata: {}", e))?;
    rows.push((
        "File Name".into(),
        input
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string(),
    ));
    rows.push(("File Size".into(), format!("{} bytes", meta.len())));

    if let Ok(img) = load_image_oriented(input) {
        rows.push(("Dimensions".into(), format!("{} × {} px", img.width(), img.height())));
        rows.push(("Color Type".into(), format!("{:?}", img.color())));
    }

    if let Ok(file) = File::open(input) {
        let mut reader = BufReader::new(file);
        if let Ok(exif_data) = exif::Reader::new().read_from_container(&mut reader) {
            let mut tags: Vec<(String, String)> = exif_data
                .fields()
                .map(|f| (f.tag.to_string(), f.display_value().with_unit(&exif_data).to_string()))
                .collect();
            tags.sort_by(|a, b| a.0.cmp(&b.0));
            rows.extend(tags);
        }
    }
    Ok(rows)
}

pub fn read_exif_datetime(input: &Path) -> Option<String> {
    let file = File::open(input).ok()?;
    let mut reader = BufReader::new(file);
    let exif_data = exif::Reader::new().read_from_container(&mut reader).ok()?;
    exif_data
        .get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)
        .or_else(|| exif_data.get_field(exif::Tag::DateTimeDigitized, exif::In::PRIMARY))
        .or_else(|| exif_data.get_field(exif::Tag::DateTime, exif::In::PRIMARY))
        .map(|f| f.display_value().to_string())
}

/// Losslessly strips APP1 (EXIF/XMP), APP3..APP15, and COM segments while keeping APP0, APP2 (ICC), and SOS bytes verbatim.
pub fn strip_jpeg_metadata_lossless(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut i = 2usize;
    while i < bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        let marker_start = i;
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let marker = bytes[i];
        i += 1;
        // Start of Scan (entropy data to EOF) — copy verbatim.
        if marker == 0xDA {
            out.extend_from_slice(&bytes[marker_start..]);
            return Some(out);
        }
        // EOI without SOS.
        if marker == 0xD9 {
            out.extend_from_slice(&[0xFF, 0xD9]);
            return Some(out);
        }
        // Standalone markers (TEM, RST0..RST7).
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            out.extend_from_slice(&bytes[marker_start..i]);
            continue;
        }
        if i + 2 > bytes.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return None;
        }
        let seg_end = i + seg_len;
        // Preserve APP0 (0xE0), APP2 ICC (0xE2), and APP14 Adobe color transform (0xEE).
        let drop_seg = marker == 0xE1 || (0xE3..=0xED).contains(&marker) || marker == 0xEF || marker == 0xFE;
        if !drop_seg {
            out.extend_from_slice(&bytes[marker_start..seg_end]);
        }
        i = seg_end;
    }
    None
}

pub fn strip_exif_metadata(input: &Path, out_dir: &Path) -> Result<PathBuf, String> {
    let ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "jpg".into());
    let out_ext = match ext.as_str() {
        "jpeg" | "jpg" => "jpg",
        "png" => "png",
        "webp" => "webp",
        "gif" => "gif",
        "tiff" | "tif" => "tiff",
        "bmp" => "bmp",
        _ => "png",
    };
    let out_path = image_output_path(out_dir, &source_stem(input), "clean", out_ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    if out_ext == "jpg" && read_exif_orientation(input) == Orientation::NoTransforms {
        if let Ok(raw) = fs::read(input) {
            if let Some(stripped) = strip_jpeg_metadata_lossless(&raw) {
                fs::write(&out_path, stripped).map_err(|e| e.to_string())?;
                return Ok(out_path);
            }
        }
    }

    if out_ext == "gif" {
        if let Ok(file) = File::open(input) {
            if let Ok(dec) = GifDecoder::new(BufReader::new(file)) {
                let mut iter = dec.into_frames();
                if let (Some(Ok(f1)), Some(Ok(f2))) = (iter.next(), iter.next()) {
                    let w_u16 = f1.buffer().width().clamp(1, u16::MAX as u32) as u16;
                    let h_u16 = f1.buffer().height().clamp(1, u16::MAX as u32) as u16;
                    let mut f = File::create(&out_path).map_err(|e| e.to_string())?;
                    let mut enc = gif::Encoder::new(&mut f, w_u16, h_u16, &[])
                        .map_err(|e| e.to_string())?;
                    if let Err(e) = enc.set_repeat(gif::Repeat::Infinite) {
                        drop(enc);
                        let _ = fs::remove_file(&out_path);
                        return Err(e.to_string());
                    }
                    let mut write_res = Ok(());
                    for fr_res in [Ok(f1), Ok(f2)].into_iter().chain(iter) {
                        let fr = match fr_res {
                            Ok(frame) => frame,
                            Err(e) => {
                                write_res = Err(e.to_string());
                                break;
                            }
                        };
                        let (num, den) = fr.delay().numer_denom_ms();
                        let delay_cs = (num.checked_div(den).unwrap_or(100) as f32 / 10.0)
                            .round()
                            .max(2.0) as u16;
                        let mut px = fr.into_buffer().into_raw();
                        let mut gf = gif::Frame::from_rgba_speed(w_u16, h_u16, &mut px, 10);
                        gf.delay = delay_cs;
                        gf.dispose = gif::DisposalMethod::Background;
                        if let Err(e) = enc.write_frame(&gf) {
                            write_res = Err(e.to_string());
                            break;
                        }
                    }
                    drop(enc);
                    if let Err(e) = write_res {
                        let _ = fs::remove_file(&out_path);
                        return Err(e);
                    }
                    return Ok(out_path);
                }
            }
        }
    }

    let img = load_image_oriented(input)?;
    save_image_hq(&img, &out_path, out_ext, 95)?;
    Ok(out_path)
}
