use super::{
    encode_image_bytes, encode_png_best, flatten_to_rgb, image_output_path,
    load_image_oriented, resize_premultiplied, save_image_format, save_image_hq, source_stem,
    CREATE_NO_WINDOW,
};
use super::edit::quantize_median_cut_kmeans;
use super::geometry::{clamp_gif_frame_alpha, normalize_gif_delay_cs, read_gif_repeat};
use color_quant::NeuQuant;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader, RgbaImage};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::BufReader;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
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

fn write_indexed_png(
    w: u32,
    h: u32,
    indices: &[u8],
    palette_rgba: &[[u8; 4]],
) -> Result<Vec<u8>, String> {
    let mut rgb_pal = Vec::with_capacity(palette_rgba.len() * 3);
    let mut trns = Vec::with_capacity(palette_rgba.len());
    let mut last_non_opaque = None;
    for (i, c) in palette_rgba.iter().enumerate() {
        rgb_pal.extend_from_slice(&c[..3]);
        trns.push(c[3]);
        if c[3] < 255 {
            last_non_opaque = Some(i);
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::High);
        enc.set_palette(rgb_pal);
        if let Some(last) = last_non_opaque {
            enc.set_trns(&trns[..=last]);
        }
        let mut writer = enc
            .write_header()
            .map_err(|e| format!("PNG palette header error: {}", e))?;
        writer
            .write_image_data(indices)
            .map_err(|e| format!("PNG palette write error: {}", e))?;
    }
    Ok(out)
}

fn nearest_palette_rgb(r: f32, g: f32, b: f32, palette: &[[u8; 3]]) -> (usize, [u8; 3]) {
    let mut best_i = 0usize;
    let mut best_d = f32::MAX;
    for (i, p) in palette.iter().enumerate() {
        let dr = r - p[0] as f32;
        let dg = g - p[1] as f32;
        let db = b - p[2] as f32;
        let d = dr * dr + dg * dg + db * db;
        if d < best_d {
            best_d = d;
            best_i = i;
        }
    }
    (best_i, palette[best_i])
}

pub(crate) fn encode_quantized_png(img: &DynamicImage, colors: usize) -> Result<Vec<u8>, String> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let px_count = (w as usize).saturating_mul(h as usize);
    let raw = rgba.as_raw();

    // Exact-palette fast path: lossless indexed PNG when <= requested `colors` unique RGBA colors exist.
    let color_limit = colors.clamp(2, 256);
    let mut exact: HashMap<[u8; 4], u8> = HashMap::with_capacity(color_limit);
    let mut exact_pal: Vec<[u8; 4]> = Vec::with_capacity(color_limit);
    let mut has_alpha = false;
    let mut has_semi_alpha = false;
    let mut overflow = false;
    for px in raw.as_chunks::<4>().0 {
        let a = px[3];
        if a < 255 {
            has_alpha = true;
            if a > 8 && a < 247 {
                has_semi_alpha = true;
            }
        }
        if !overflow {
            if let std::collections::hash_map::Entry::Vacant(v) = exact.entry(*px) {
                if exact_pal.len() < color_limit {
                    let idx = exact_pal.len() as u8;
                    exact_pal.push(*px);
                    v.insert(idx);
                } else {
                    overflow = true;
                }
            }
        }
    }
    if !overflow {
        // Put transparent entries first so trailing opaque entries can be omitted from tRNS.
        exact_pal.sort_by_key(|c| c[3]);
        exact.clear();
        for (i, c) in exact_pal.iter().enumerate() {
            exact.insert(*c, i as u8);
        }
        let mut indices = Vec::with_capacity(px_count);
        for px in raw.as_chunks::<4>().0 {
            indices.push(exact[px]);
        }
        return write_indexed_png(w, h, &indices, &exact_pal);
    }

    // Semi-transparent images keep 4D RGBA NeuQuant so soft edges stay smooth.
    if has_semi_alpha {
        let mut raw_mut = raw.to_vec();
        let sample_fac = (px_count / 256).clamp(1, 10) as i32;
        let nq = NeuQuant::new(sample_fac, colors.clamp(16, 256), &raw_mut);
        let palette = nq.color_map_rgba();
        let mut indices = Vec::with_capacity(px_count);
        for px in raw_mut.as_chunks_mut::<4>().0 {
            indices.push(nq.index_of(px) as u8);
        }
        let pal_vec: Vec<[u8; 4]> = palette.as_chunks::<4>().0.to_vec();
        return write_indexed_png(w, h, &indices, &pal_vec);
    }

    // Opaque or binary-alpha: Median-Cut + K-means++ with pinned transparent index 0 (reserving 1 slot so total <= colors).
    let max_opaque = if has_alpha {
        color_limit.saturating_sub(1).clamp(1, 255)
    } else {
        color_limit
    };
    let stride = (px_count / 16_384).max(1);
    let mut samples = Vec::with_capacity(px_count.min(16_384));
    let mut opaque_seen = 0usize;
    for px in raw.as_chunks::<4>().0 {
        if px[3] >= 128 {
            if opaque_seen.is_multiple_of(stride) {
                samples.push([px[0], px[1], px[2]]);
            }
            opaque_seen += 1;
        }
    }
    if samples.is_empty() {
        let indices = vec![0u8; px_count];
        return write_indexed_png(w, h, &indices, &[[0, 0, 0, 0]]);
    }
    let rgb_pal = quantize_median_cut_kmeans(&samples, max_opaque);
    let offset = if has_alpha { 1usize } else { 0usize };
    let mut pal_rgba = Vec::with_capacity(rgb_pal.len() + offset);
    if has_alpha {
        pal_rgba.push([0, 0, 0, 0]);
    }
    for c in &rgb_pal {
        pal_rgba.push([c[0], c[1], c[2], 255]);
    }

    let wu = w as usize;
    let hu = h as usize;
    let mut curr_err = vec![[0.0f32; 3]; wu];
    let mut next_err = vec![[0.0f32; 3]; wu];
    let mut indices = vec![0u8; px_count];
    for y in 0..hu {
        for x in 0..wu {
            let p_idx = y * wu + x;
            let px = &raw[p_idx * 4..p_idx * 4 + 4];
            if has_alpha && px[3] < 128 {
                indices[p_idx] = 0;
                continue;
            }
            let r = (px[0] as f32 + curr_err[x][0]).clamp(0.0, 255.0);
            let g = (px[1] as f32 + curr_err[x][1]).clamp(0.0, 255.0);
            let b = (px[2] as f32 + curr_err[x][2]).clamp(0.0, 255.0);
            let (pi, chosen) = nearest_palette_rgb(r, g, b, &rgb_pal);
            indices[p_idx] = (pi + offset) as u8;
            let er = r - chosen[0] as f32;
            let eg = g - chosen[1] as f32;
            let eb = b - chosen[2] as f32;
            if x + 1 < wu && (!has_alpha || raw[(p_idx + 1) * 4 + 3] >= 128) {
                curr_err[x + 1][0] += er * (7.0 / 16.0);
                curr_err[x + 1][1] += eg * (7.0 / 16.0);
                curr_err[x + 1][2] += eb * (7.0 / 16.0);
            }
            if y + 1 < hu {
                let nr = (y + 1) * wu;
                if x > 0 && (!has_alpha || raw[(nr + x - 1) * 4 + 3] >= 128) {
                    next_err[x - 1][0] += er * (3.0 / 16.0);
                    next_err[x - 1][1] += eg * (3.0 / 16.0);
                    next_err[x - 1][2] += eb * (3.0 / 16.0);
                }
                if !has_alpha || raw[(nr + x) * 4 + 3] >= 128 {
                    next_err[x][0] += er * (5.0 / 16.0);
                    next_err[x][1] += eg * (5.0 / 16.0);
                    next_err[x][2] += eb * (5.0 / 16.0);
                }
                if x + 1 < wu && (!has_alpha || raw[(nr + x + 1) * 4 + 3] >= 128) {
                    next_err[x + 1][0] += er * (1.0 / 16.0);
                    next_err[x + 1][1] += eg * (1.0 / 16.0);
                    next_err[x + 1][2] += eb * (1.0 / 16.0);
                }
            }
        }
        std::mem::swap(&mut curr_err, &mut next_err);
        next_err.fill([0.0; 3]);
    }
    write_indexed_png(w, h, &indices, &pal_rgba)
}

fn read_exif_orientation(path: &Path) -> Result<Orientation, String> {
    let reader = ImageReader::open(path)
        .map_err(|e| format!("Failed to open image: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("Failed to detect image format: {}", e))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("Failed to decode image header: {}", e))?;
    Ok(decoder.orientation().unwrap_or(Orientation::NoTransforms))
}

fn is_lossless_webp_file(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    use std::io::Read as _;
    let mut hdr = [0u8; 16];
    if f.read_exact(&mut hdr).is_err() {
        return false;
    }
    &hdr[0..4] == b"RIFF" && &hdr[8..12] == b"WEBP" && &hdr[12..16] == b"VP8L"
}

pub fn compress_image(
    input: &Path,
    out_dir: &Path,
    format_override: Option<&str>,
    quality: u8,
) -> Result<OptimizeResult, String> {
    let src_ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "jpg".into());
    let norm_src = match src_ext.as_str() {
        "jpeg" => "jpg",
        other => other,
    };
    let explicit_fmt = format_override
        .map(str::trim)
        .filter(|f| !f.is_empty() && !f.eq_ignore_ascii_case("original"));
    if explicit_fmt.is_none() && norm_src == "gif" {
        return compress_gif(input, out_dir, 128, 100);
    }

    let orig_bytes = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    let img = load_image_oriented(input)?;
    let target_ext = match explicit_fmt {
        Some(f) => f.to_ascii_lowercase(),
        None => match norm_src {
            "jpg" => "jpg".into(),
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
        let lossless = encode_png_best(&img)?;
        let (chosen, lbl) = if bytes.len() < lossless.len() {
            (bytes, format!("PNG {} colors", colors))
        } else {
            (lossless, "PNG Lossless".into())
        };
        crate::state::write_file_atomic(&out_path, &chosen)?;
        lbl
    } else if target_ext == "png" {
        let bytes = encode_png_best(&img)?;
        crate::state::write_file_atomic(&out_path, &bytes)?;
        "PNG Lossless".into()
    } else if target_ext == "webp" {
        save_image_format(&img, &out_path, "webp", q)?;
        if q < 100 && !is_lossless_webp_file(&out_path) {
            format!("WEBP Q{}", q)
        } else if q < 100 {
            "WEBP Lossless (no FFmpeg)".into()
        } else {
            "WEBP Lossless".into()
        }
    } else {
        save_image_format(&img, &out_path, &target_ext, q)?;
        format!("{} Q{}", target_ext.to_uppercase(), q)
    };
    let mut out_bytes = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    let same_fmt = norm_src == target_ext;
    if same_fmt && orig_bytes > 0 && out_bytes >= orig_bytes {
        let orig_data = fs::read(input).map_err(|e| e.to_string())?;
        crate::state::write_file_atomic(&out_path, &orig_data)?;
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

fn encode_webp_bytes_q(img: &DynamicImage, q: u8) -> Result<(Vec<u8>, bool), String> {
    if q < 100 && crate::state::find_binary("ffmpeg").is_some() {
        let tmp_out = std::env::temp_dir().join(format!("hustfy-kb-{}.webp", Uuid::new_v4()));
        save_image_format(img, &tmp_out, "webp", q)?;
        let lossy = !is_lossless_webp_file(&tmp_out);
        let bytes = fs::read(&tmp_out).map_err(|e| e.to_string());
        let _ = fs::remove_file(&tmp_out);
        return Ok((bytes?, lossy));
    }
    Ok((encode_image_bytes(img, "webp", 100)?, false))
}

pub fn reduce_image_to_kb(
    input: &Path,
    out_dir: &Path,
    target_kb: u32,
    out_ext: &str,
) -> Result<OptimizeResult, String> {
    let orig_bytes = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    let safe_kb = target_kb.max(5);
    let target_bytes = (safe_kb as usize) * 1024;
    let target_ext = match out_ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "webp" => "webp",
        "png" => "png",
        _ => "jpg",
    };
    let out_path =
        image_output_path(out_dir, &source_stem(input), &format!("{}kb", safe_kb), target_ext);
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;

    let src_ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let norm_src = if src_ext == "jpeg" { "jpg" } else { src_ext.as_str() };
    let orient = read_exif_orientation(input).unwrap_or(Orientation::NoTransforms);
    if norm_src == target_ext
        && orient == Orientation::NoTransforms
        && orig_bytes > 0
        && orig_bytes <= target_bytes as u64
    {
        let raw = fs::read(input).map_err(|e| e.to_string())?;
        crate::state::write_file_atomic(&out_path, &raw)?;
        let dims = image::image_dimensions(input).unwrap_or((0, 0));
        return Ok(OptimizeResult {
            output_path: out_path,
            original_bytes: orig_bytes,
            output_bytes: orig_bytes,
            detail: format!("Kept original · {}×{}", dims.0, dims.1),
        });
    }

    let orig_img = load_image_oriented(input)?;
    let base_img = if target_ext == "jpg" {
        DynamicImage::ImageRgb8(flatten_to_rgb(&orig_img))
    } else {
        orig_img
    };
    let (bw, bh) = (base_img.width(), base_img.height());

    let scale_for_step = |step: i32| -> (u32, u32) {
        if step == 0 {
            return (bw, bh);
        }
        let factor = 0.85_f32.powi(step);
        let nw = ((bw as f32 * factor).round() as u32).max(1);
        let nh = ((bh as f32 * factor).round() as u32).max(1);
        (nw, nh)
    };

    let mut best_bytes: Option<(Vec<u8>, String, u32, u32)> = None;

    if target_ext == "png" {
        for step in 0..30 {
            let (nw, nh) = scale_for_step(step);
            let img = if step == 0 {
                base_img.clone()
            } else {
                resize_premultiplied(&base_img, nw, nh, FilterType::Lanczos3)
            };
            if step == 0 {
                if let Ok(lossless) = encode_png_best(&img) {
                    if lossless.len() <= target_bytes {
                        best_bytes = Some((lossless, "PNG Lossless".into(), img.width(), img.height()));
                        break;
                    }
                }
            }
            let mut fit = None;
            let mut last_16: Option<Vec<u8>> = None;
            for colors in [256usize, 128, 64, 32, 16] {
                let bytes = encode_quantized_png(&img, colors)?;
                if bytes.len() <= target_bytes {
                    fit = Some((bytes, format!("PNG {} colors", colors)));
                    break;
                }
                if colors == 16 {
                    last_16 = Some(bytes);
                }
            }
            if let Some((bytes, lbl)) = fit {
                best_bytes = Some((bytes, lbl, img.width(), img.height()));
                break;
            }
            let fallback = match last_16 {
                Some(b) => b,
                None => encode_quantized_png(&img, 16)?,
            };
            best_bytes = Some((fallback, "PNG 16 colors".into(), img.width(), img.height()));
            if nw.max(nh) <= 32 || nw == 1 || nh == 1 {
                break;
            }
        }
    } else {
        let encode_q = |img: &DynamicImage, q: u8| -> Result<(Vec<u8>, String), String> {
            if target_ext == "webp" {
                let (b, lossy) = encode_webp_bytes_q(img, q)?;
                let lbl = if lossy {
                    format!("WEBP Q{}", q)
                } else {
                    "WEBP Lossless".into()
                };
                Ok((b, lbl))
            } else {
                Ok((encode_image_bytes(img, "jpg", q)?, format!("Q{}", q)))
            }
        };

        let webp_has_lossy = target_ext == "webp" && crate::state::find_binary("ffmpeg").is_some();
        // Phase 1: hold quality >= Q45 before downscaling so photos stay crisp.
        let mut found = false;
        for step in 0..30 {
            let (nw, nh) = scale_for_step(step);
            let img = if step == 0 {
                base_img.clone()
            } else {
                resize_premultiplied(&base_img, nw, nh, FilterType::Lanczos3)
            };
            if target_ext == "webp" && !webp_has_lossy {
                let (bytes, lbl) = encode_q(&img, 100)?;
                if bytes.len() <= target_bytes {
                    best_bytes = Some((bytes, lbl, img.width(), img.height()));
                    found = true;
                    break;
                }
                best_bytes = Some((bytes, lbl, img.width(), img.height()));
                if nw.max(nh) <= 32 || nw == 1 || nh == 1 {
                    found = true; // No lossy fallback available without FFmpeg.
                    break;
                }
                continue;
            }
            let mut lo = 45u8;
            let mut hi = 95u8;
            let mut fit: Option<(Vec<u8>, String)> = None;
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let (bytes, lbl) = encode_q(&img, mid)?;
                if bytes.len() <= target_bytes {
                    fit = Some((bytes, lbl));
                    if mid == 95 {
                        break;
                    }
                    lo = mid.saturating_add(1);
                } else if mid <= 45 {
                    break;
                } else {
                    hi = mid - 1;
                }
            }
            if let Some((bytes, lbl)) = fit {
                best_bytes = Some((bytes, lbl, img.width(), img.height()));
                found = true;
                break;
            }
            let (fb, lbl) = encode_q(&img, 45)?;
            best_bytes = Some((fb, lbl, img.width(), img.height()));
            if nw.max(nh) <= 64 || nw == 1 || nh == 1 {
                break;
            }
        }

        // Phase 2: only drop below Q45 (down to Q12) if Q45 at min scale still exceeds target.
        if !found && !(target_ext == "webp" && !webp_has_lossy) {
            for step in 0..30 {
                let (nw, nh) = scale_for_step(step);
                let img = if step == 0 {
                    base_img.clone()
                } else {
                    resize_premultiplied(&base_img, nw, nh, FilterType::Lanczos3)
                };
                let mut lo = 12u8;
                let mut hi = 44u8;
                let mut fit: Option<(Vec<u8>, String)> = None;
                while lo <= hi {
                    let mid = lo + (hi - lo) / 2;
                    let (bytes, lbl) = encode_q(&img, mid)?;
                    if bytes.len() <= target_bytes {
                        fit = Some((bytes, lbl));
                        if mid == 44 {
                            break;
                        }
                        lo = mid.saturating_add(1);
                    } else if mid <= 12 {
                        break;
                    } else {
                        hi = mid - 1;
                    }
                }
                if let Some((bytes, lbl)) = fit {
                    best_bytes = Some((bytes, lbl, img.width(), img.height()));
                    break;
                }
                let (fb, lbl) = encode_q(&img, 12)?;
                best_bytes = Some((fb, lbl, img.width(), img.height()));
                if nw.max(nh) <= 32 || nw == 1 || nh == 1 {
                    break;
                }
            }
        }
    }

    let (bytes, q_lbl, w, h) =
        best_bytes.ok_or_else(|| format!("Failed to compress {}", target_ext.to_uppercase()))?;
    crate::state::write_file_atomic(&out_path, &bytes)?;
    let detail = if bytes.len() > target_bytes {
        format!("{} · {}×{} (min reached)", q_lbl, w, h)
    } else {
        format!("{} · {}×{}", q_lbl, w, h)
    };
    Ok(OptimizeResult {
        output_path: out_path,
        original_bytes: orig_bytes,
        output_bytes: bytes.len() as u64,
        detail,
    })
}

pub fn reduce_jpg_to_kb(
    input: &Path,
    out_dir: &Path,
    target_kb: u32,
) -> Result<OptimizeResult, String> {
    reduce_image_to_kb(input, out_dir, target_kb, "jpg")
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
    let repeat = read_gif_repeat(input);
    let out_path = image_output_path(out_dir, &source_stem(input), "compressed", "gif");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let tmp_path = out_dir.join(format!(".hustfy-gif-{}.tmp.gif", Uuid::new_v4()));

    // Prefer FFmpeg diff palettegen/paletteuse when available for cleaner dithering & smaller output.
    if let Some(ffmpeg) = crate::state::find_binary("ffmpeg") {
        let vf = if safe_scale < 100 {
            format!(
                "format=rgba,premultiply=inplace=1,scale='max(2,trunc(iw*{}/100/2)*2)':-1:flags=lanczos,unpremultiply=inplace=1,split[s0][s1];[s0]palettegen=max_colors={}:stats_mode=diff:reserve_transparent=1[p];[s1][p]paletteuse=dither=sierra2_4a:alpha_threshold=128",
                safe_scale, safe_colors
            )
        } else {
            format!(
                "format=rgba,split[s0][s1];[s0]palettegen=max_colors={}:stats_mode=diff:reserve_transparent=1[p];[s1][p]paletteuse=dither=sierra2_4a:alpha_threshold=128",
                safe_colors
            )
        };
        let loop_arg = match repeat {
            Some(gif::Repeat::Infinite) => "0".to_string(),
            Some(gif::Repeat::Finite(0)) | None => "-1".to_string(),
            Some(gif::Repeat::Finite(n)) => n.to_string(),
        };
        let mut cmd = std::process::Command::new(&ffmpeg);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-y", "-i"])
            .arg(input)
            .args(["-vf", &vf, "-loop", &loop_arg])
            .arg(&tmp_path);
        let ok = crate::state::run_command_with_timeout(
            &mut cmd,
            std::time::Duration::from_secs(180),
            "FFmpeg GIF compress",
        )
        .map(|out| out.status.success())
        .unwrap_or(false)
            && tmp_path.is_file();
        if ok {
            let mut out_bytes = fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
            let mut detail = {
                let dims = image::image_dimensions(&tmp_path).unwrap_or((0, 0));
                format!("{} colors · {}×{} (FFmpeg)", safe_colors, dims.0, dims.1)
            };
            if safe_scale == 100 && orig_bytes > 0 && out_bytes >= orig_bytes {
                let _ = fs::remove_file(&tmp_path);
                let raw = fs::read(input).map_err(|e| e.to_string())?;
                crate::state::write_file_atomic(&out_path, &raw)?;
                out_bytes = orig_bytes;
                detail = "Kept original (already optimal)".into();
            } else {
                crate::state::replace_file_atomic(&tmp_path, &out_path)?;
            }
            return Ok(OptimizeResult {
                output_path: out_path,
                original_bytes: orig_bytes,
                output_bytes: out_bytes,
                detail,
            });
        }
        let _ = fs::remove_file(&tmp_path);
    }

    let decoder = super::open_gif_decoder_bounded(input)?;
    let mut frames_iter = decoder.into_frames();
    let first_frame = frames_iter
        .next()
        .ok_or_else(|| "GIF contains no frames".to_string())?
        .map_err(|e| format!("Failed to decode GIF frame: {}", e))?;

    let scale = (safe_scale as f32) / 100.0;
    let first_buf = first_frame.buffer();
    let out_w =
        ((first_buf.width() as f32 * scale).round().max(1.0) as u32).min(u16::MAX as u32) as u16;
    let out_h =
        ((first_buf.height() as f32 * scale).round().max(1.0) as u32).min(u16::MAX as u32) as u16;

    let speed = if safe_colors <= 64 {
        20
    } else if safe_colors <= 128 {
        15
    } else {
        10
    };

    let out_file = File::create(&tmp_path).map_err(|e| e.to_string())?;
    let mut encoder = match gif::Encoder::new(out_file, out_w, out_h, &[]) {
        Ok(e) => e,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Failed to init GIF encoder: {}", e));
        }
    };
    if let Some(rep) = repeat {
        if let Err(e) = encoder.set_repeat(rep) {
            drop(encoder);
            let _ = fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
    }

    let mut frame_count = 0usize;
    let stream_res = (|| -> Result<(), String> {
        for frame_res in std::iter::once(Ok(first_frame)).chain(frames_iter) {
            let frame = frame_res.map_err(|e| format!("Failed to decode GIF frame: {}", e))?;
            let (num, den) = frame.delay().numer_denom_ms();
            let delay_ms = num.checked_div(den).unwrap_or(0);
            let delay_cs = normalize_gif_delay_cs(delay_ms);
            let raw_buf = frame.into_buffer();
            let mut rgba: RgbaImage = if scale < 0.999 {
                resize_premultiplied(
                    &DynamicImage::ImageRgba8(raw_buf),
                    out_w as u32,
                    out_h as u32,
                    FilterType::Lanczos3,
                )
                .to_rgba8()
            } else {
                raw_buf
            };
            clamp_gif_frame_alpha(rgba.as_mut());
            let has_alpha = rgba.pixels().any(|p| p[3] < 128);
            let mut opaque_rgba = Vec::new();
            for px in rgba.pixels() {
                if px[3] >= 128 {
                    opaque_rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            let max_opaque = if has_alpha {
                (safe_colors as usize).saturating_sub(1).clamp(2, 255)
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

    let finish_res = encoder
        .into_inner()
        .map(drop)
        .map_err(|e| format!("Failed to finalize GIF: {}", e));
    if let Err(e) = stream_res.and(finish_res) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    let mut out_bytes = fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
    let mut detail = format!("{} frames · {}×{}", frame_count, out_w, out_h);
    if safe_scale == 100 && orig_bytes > 0 && out_bytes >= orig_bytes {
        let _ = fs::remove_file(&tmp_path);
        let raw = fs::read(input).map_err(|e| e.to_string())?;
        crate::state::write_file_atomic(&out_path, &raw)?;
        out_bytes = orig_bytes;
        detail = "Kept original (already optimal)".into();
    } else {
        crate::state::replace_file_atomic(&tmp_path, &out_path)?;
    }
    Ok(OptimizeResult {
        output_path: out_path,
        original_bytes: orig_bytes,
        output_bytes: out_bytes,
        detail,
    })
}

fn is_drop_svg_tag(name_lower: &str) -> bool {
    let local = name_lower.rsplit(':').next().unwrap_or(name_lower);
    matches!(local, "metadata" | "title" | "desc") || name_lower == "sodipodi:namedview"
}

fn is_editor_attr_name(name_lower: &str) -> bool {
    name_lower.starts_with("inkscape:")
        || name_lower.starts_with("sodipodi:")
        || name_lower == "data-name"
}

fn find_raw_tag_close(rest: &str, tag: &str) -> Option<usize> {
    let close_needle = format!("</{}", tag);
    let needle = close_needle.as_bytes();
    let bytes = rest.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let sub = &bytes[pos..];
        if sub.len() >= 9 && sub[..9].eq_ignore_ascii_case(b"<![cdata[") {
            let end = rest[pos..].find("]]>").map(|p| p + 3).unwrap_or(rest.len() - pos);
            pos += end;
            continue;
        }
        if sub.starts_with(b"<!--") {
            let end = rest[pos + 4..]
                .find("-->")
                .map(|p| 4 + p + 3)
                .unwrap_or(rest.len() - pos);
            pos += end;
            continue;
        }
        if sub.len() >= needle.len() && sub[..needle.len()].eq_ignore_ascii_case(needle) {
            let after = pos + needle.len();
            let ok_bound = bytes
                .get(after)
                .is_some_and(|b| matches!(b, b'>' | b' ' | b'\t' | b'\n' | b'\r'));
            if ok_bound {
                if let Some(gt_rel) = rest[after..].find('>') {
                    return Some(after + gt_rel + 1);
                }
            }
        }
        pos += 1;
    }
    None
}

/// Quote-, CDATA-, `<script>`-, and `<style>`-aware SVG minifier.
fn minify_svg_markup(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut drop_stack: Vec<String> = Vec::new();
    let mut preserve_stack: Vec<(String, bool)> = Vec::new();
    let mut raw_body_tag: Option<String> = None;

    let preserve_ws = |stack: &[(String, bool)]| stack.last().is_some_and(|(_, p)| *p);

    while i < len {
        let rest = &raw[i..];

        // Inside <script> or <style>: emit verbatim until matching closing tag outside CDATA/comments.
        if let Some(tag) = raw_body_tag.as_deref() {
            if let Some(end_off) = find_raw_tag_close(rest, tag) {
                if drop_stack.is_empty() {
                    out.push_str(&rest[..end_off]);
                }
                i += end_off;
                raw_body_tag = None;
                continue;
            }
            if drop_stack.is_empty() {
                out.push_str(rest);
            }
            break;
        }

        // CDATA block: copy verbatim (unless inside dropped element).
        if rest.starts_with("<![CDATA[") {
            let end_off = rest.find("]]>").map(|p| p + 3).unwrap_or(rest.len());
            if drop_stack.is_empty() {
                out.push_str(&rest[..end_off]);
            }
            i += end_off;
            continue;
        }

        // XML comment: drop always.
        if let Some(after_open) = rest.strip_prefix("<!--") {
            let end_off = after_open.find("-->").map(|p| 4 + p + 3).unwrap_or(rest.len());
            i += end_off;
            continue;
        }

        // Processing instruction <?xml ...?> or doctype <!DOCTYPE ...>: keep verbatim outside dropped tags.
        if let Some(after_open) = rest.strip_prefix("<?") {
            let end_off = after_open.find("?>").map(|p| 2 + p + 2).unwrap_or(rest.len());
            if drop_stack.is_empty() {
                out.push_str(&rest[..end_off]);
            }
            i += end_off;
            continue;
        }
        if rest.starts_with("<!") {
            // Quote-aware scan to '>'.
            let mut j = 2usize;
            let mut q: Option<u8> = None;
            while j < rest.len() {
                let b = rest.as_bytes()[j];
                match q {
                    Some(qc) if b == qc => q = None,
                    None if b == b'"' || b == b'\'' => q = Some(b),
                    None if b == b'>' => {
                        j += 1;
                        break;
                    }
                    _ => {}
                }
                j += 1;
            }
            if drop_stack.is_empty() {
                out.push_str(&rest[..j]);
            }
            i += j;
            continue;
        }

        // Start or end tag.
        if bytes[i] == b'<' {
            let mut j = i + 1;
            let mut q: Option<u8> = None;
            while j < len {
                let b = bytes[j];
                match q {
                    Some(qc) if b == qc => q = None,
                    None if b == b'"' || b == b'\'' => q = Some(b),
                    None if b == b'>' => {
                        j += 1;
                        break;
                    }
                    _ => {}
                }
                j += 1;
            }
            let tag_raw = &raw[i..j];
            i = j;
            if tag_raw.len() < 3 || !tag_raw.ends_with('>') {
                if drop_stack.is_empty() {
                    out.push_str(tag_raw);
                }
                continue;
            }

            let inner = &tag_raw[1..tag_raw.len() - 1];
            let trimmed_inner = inner.trim();
            if let Some(after_slash) = trimmed_inner.strip_prefix('/') {
                let name = after_slash
                    .split(|c: char| c.is_ascii_whitespace())
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if let Some(top) = drop_stack.last() {
                    if *top == name {
                        drop_stack.pop();
                    }
                    continue;
                }
                if let Some(pos) = preserve_stack.iter().rposition(|(n, _)| *n == name) {
                    preserve_stack.truncate(pos);
                }
                out.push_str("</");
                out.push_str(after_slash.trim());
                out.push('>');
                continue;
            }

            let self_close = trimmed_inner.ends_with('/');
            let body = if self_close {
                trimmed_inner[..trimmed_inner.len() - 1].trim_end()
            } else {
                trimmed_inner
            };
            let name_end = body
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(body.len());
            let tag_name = &body[..name_end];
            let tag_name_low = tag_name.to_ascii_lowercase();
            let local_name = tag_name_low.rsplit(':').next().unwrap_or(&tag_name_low);

            if !drop_stack.is_empty() {
                if is_drop_svg_tag(&tag_name_low) && !self_close {
                    drop_stack.push(tag_name_low);
                }
                continue;
            }
            if is_drop_svg_tag(&tag_name_low) {
                if !self_close {
                    drop_stack.push(tag_name_low);
                }
                continue;
            }

            // Parse attributes quote-aware, dropping editor attrs and checking xml:space="preserve".
            let attrs_str = &body[name_end..];
            let ab = attrs_str.as_bytes();
            let mut ai = 0usize;
            let mut kept_attrs = String::new();
            let mut xml_space_preserve =
                matches!(local_name, "text" | "tspan" | "textpath") || preserve_ws(&preserve_stack);
            while ai < ab.len() {
                while ai < ab.len() && ab[ai].is_ascii_whitespace() {
                    ai += 1;
                }
                if ai >= ab.len() {
                    break;
                }
                let ns = ai;
                while ai < ab.len() && !ab[ai].is_ascii_whitespace() && ab[ai] != b'=' {
                    ai += 1;
                }
                let attr_name = &attrs_str[ns..ai];
                let attr_name_low = attr_name.to_ascii_lowercase();
                while ai < ab.len() && ab[ai].is_ascii_whitespace() {
                    ai += 1;
                }
                let mut val_slice = "";
                let mut has_val = false;
                if ai < ab.len() && ab[ai] == b'=' {
                    has_val = true;
                    ai += 1;
                    while ai < ab.len() && ab[ai].is_ascii_whitespace() {
                        ai += 1;
                    }
                    let vs = ai;
                    if ai < ab.len() && (ab[ai] == b'"' || ab[ai] == b'\'') {
                        let qc = ab[ai];
                        ai += 1;
                        while ai < ab.len() && ab[ai] != qc {
                            ai += 1;
                        }
                        if ai < ab.len() {
                            ai += 1;
                        }
                        val_slice = &attrs_str[vs..ai];
                    } else {
                        while ai < ab.len() && !ab[ai].is_ascii_whitespace() {
                            ai += 1;
                        }
                        val_slice = &attrs_str[vs..ai];
                    }
                }
                if is_editor_attr_name(&attr_name_low) {
                    continue;
                }
                if attr_name_low == "xml:space" {
                    let unq = val_slice.trim_matches(|c| c == '"' || c == '\'');
                    if unq.eq_ignore_ascii_case("preserve") {
                        xml_space_preserve = true;
                    } else if unq.eq_ignore_ascii_case("default") {
                        xml_space_preserve = false;
                    }
                }
                kept_attrs.push(' ');
                kept_attrs.push_str(attr_name);
                if has_val {
                    kept_attrs.push('=');
                    kept_attrs.push_str(val_slice);
                }
            }

            if !preserve_ws(&preserve_stack) && out.ends_with(' ') {
                out.pop();
            }
            out.push('<');
            out.push_str(tag_name);
            out.push_str(&kept_attrs);
            if self_close {
                out.push_str("/>");
            } else {
                out.push('>');
                if matches!(local_name, "script" | "style") {
                    raw_body_tag = Some(tag_name_low);
                } else {
                    preserve_stack.push((tag_name_low, xml_space_preserve));
                }
            }
            continue;
        }

        // Text node outside tags.
        let start = i;
        while i < len && bytes[i] != b'<' {
            i += 1;
        }
        if !drop_stack.is_empty() {
            continue;
        }
        let text = &raw[start..i];
        if preserve_ws(&preserve_stack) {
            out.push_str(text);
        } else {
            let mut prev_ws = out.is_empty() || out.ends_with('>') || out.ends_with(' ');
            for ch in text.chars() {
                if ch.is_whitespace() {
                    if !prev_ws {
                        out.push(' ');
                        prev_ws = true;
                    }
                } else {
                    out.push(ch);
                    prev_ws = false;
                }
            }
        }
    }
    out.trim().to_string()
}

pub fn compress_svg(input: &Path, out_dir: &Path) -> Result<OptimizeResult, String> {
    let raw = fs::read_to_string(input).map_err(|e| format!("Failed to read SVG: {}", e))?;
    let orig_bytes = raw.len() as u64;
    let minified = minify_svg_markup(&raw);
    if !minified.to_ascii_lowercase().contains("<svg") {
        return Err("File does not appear to contain valid <svg> markup".into());
    }
    let out_path = image_output_path(out_dir, &source_stem(input), "min", "svg");
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    crate::state::write_file_atomic(&out_path, minified.as_bytes())?;
    let out_bytes = minified.len() as u64;
    Ok(OptimizeResult {
        output_path: out_path,
        original_bytes: orig_bytes,
        output_bytes: out_bytes,
        detail: "Minified SVG".into(),
    })
}

fn read_png_text_chunks(input: &Path) -> Vec<(String, String)> {
    let Ok(bytes) = fs::read(input) else {
        return Vec::new();
    };
    const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 8 || &bytes[..8] != PNG_SIG {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut i = 8usize;
    while i + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
        let ctype = &bytes[i + 4..i + 8];
        let data_start = i + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            break;
        };
        if data_end + 4 > bytes.len() {
            break;
        }
        let data = &bytes[data_start..data_end];
        if ctype == b"tEXt" {
            if let Some(nul) = data.iter().position(|&b| b == 0) {
                let k = String::from_utf8_lossy(&data[..nul]).to_string();
                let v = String::from_utf8_lossy(&data[nul + 1..]).chars().take(160).collect();
                rows.push((format!("PNG tEXt: {}", k), v));
            }
        } else if ctype == b"iTXt" {
            if let Some(nul) = data.iter().position(|&b| b == 0) {
                let k = String::from_utf8_lossy(&data[..nul]).to_string();
                let rest = &data[nul + 1..];
                if rest.len() >= 2 {
                    let comp_flag = rest[0];
                    let after_flags = &rest[2..];
                    if let Some(n1) = after_flags.iter().position(|&b| b == 0) {
                        let after_lang = &after_flags[n1 + 1..];
                        if let Some(n2) = after_lang.iter().position(|&b| b == 0) {
                            let val_raw = &after_lang[n2 + 1..];
                            let v = if comp_flag == 0 {
                                String::from_utf8_lossy(val_raw).chars().take(160).collect()
                            } else {
                                "(compressed iTXt)".into()
                            };
                            rows.push((format!("PNG iTXt: {}", k), v));
                        }
                    }
                }
            }
        } else if ctype == b"zTXt" {
            if let Some(nul) = data.iter().position(|&b| b == 0) {
                let k = String::from_utf8_lossy(&data[..nul]).to_string();
                rows.push((format!("PNG zTXt: {}", k), "(compressed text chunk)".into()));
            }
        } else if ctype == b"eXIf" {
            rows.push(("PNG eXIf".into(), format!("{} bytes", len)));
        } else if ctype == b"IEND" {
            break;
        }
        i = data_end + 4;
    }
    rows
}

fn read_jpeg_extra_metadata(input: &Path) -> Vec<(String, String)> {
    let Ok(bytes) = fs::read(input) else {
        return Vec::new();
    };
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut i = 2usize;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            break;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        let payload = &bytes[i + 2..i + seg_len];
        if marker == 0xFE {
            let txt: String = String::from_utf8_lossy(payload).chars().take(160).collect();
            rows.push(("JPEG Comment".into(), txt));
        } else if marker == 0xE1 && payload.starts_with(b"http://ns.adobe.com/xap/1.0/\0") {
            rows.push(("XMP".into(), format!("{} bytes", payload.len())));
        } else if marker == 0xED && payload.starts_with(b"Photoshop 3.0\0") {
            rows.push(("IPTC / Photoshop".into(), format!("{} bytes", payload.len())));
        }
        i += seg_len;
    }
    rows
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

    // Use header-only dimension probe + EXIF orientation so portrait photos report oriented dims.
    let mut orient_swap = false;
    if let Ok(file) = File::open(input) {
        let mut reader = BufReader::new(file);
        if let Ok(exif_data) = exif::Reader::new().read_from_container(&mut reader) {
            if let Some(f) = exif_data.get_field(exif::Tag::Orientation, exif::In::PRIMARY) {
                if let Some(v) = f.value.get_uint(0) {
                    orient_swap = matches!(v, 5..=8);
                }
            }
        }
    }
    if let Ok((w, h)) = image::image_dimensions(input) {
        let (ow, oh) = if orient_swap { (h, w) } else { (w, h) };
        rows.push(("Dimensions".into(), format!("{} × {} px", ow, oh)));
    } else if let Ok(img) = load_image_oriented(input) {
        rows.push(("Dimensions".into(), format!("{} × {} px", img.width(), img.height())));
    }
    if let Ok(reader) = ImageReader::open(input).and_then(|r| r.with_guessed_format()) {
        if let Some(fmt) = reader.format() {
            rows.push(("Format".into(), format!("{:?}", fmt)));
        }
        if let Ok(dec) = reader.into_decoder() {
            rows.push(("Color Type".into(), format!("{:?}", dec.color_type())));
        }
    }

    if let Ok(file) = File::open(input) {
        let mut reader = BufReader::new(file);
        if let Ok(exif_data) = exif::Reader::new().read_from_container(&mut reader) {
            let mut tags: Vec<(String, String)> = exif_data
                .fields()
                .map(|f| {
                    let prefix = match f.ifd_num {
                        exif::In::PRIMARY => "IFD0",
                        exif::In::THUMBNAIL => "IFD1",
                        _ => "EXIF",
                    };
                    (
                        format!("[{}] {}", prefix, f.tag),
                        f.display_value().with_unit(&exif_data).to_string(),
                    )
                })
                .collect();
            tags.sort_by(|a, b| a.0.cmp(&b.0));
            rows.extend(tags);
        }
    }

    let ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "png" {
        rows.extend(read_png_text_chunks(input));
    } else if matches!(ext.as_str(), "jpg" | "jpeg") {
        rows.extend(read_jpeg_extra_metadata(input));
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

/// Losslessly strips APP0 JFXX thumbnails, APP1 (EXIF/XMP), non-ICC APP2, APP3..APP13, APP15,
/// COM segments, and post-EOI trailers (Motion Photos / gainmaps). Handles progressive multi-scan JPEGs.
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

        // End of Image — stop strictly so trailing Motion Photo MP4 / gainmaps are dropped.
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
        let payload = &bytes[i + 2..seg_end];

        if marker == 0xDA {
            // Start of Scan header + entropy-coded data until next non-stuffed/non-RST marker.
            out.extend_from_slice(&bytes[marker_start..seg_end]);
            let mut j = seg_end;
            let mut found_next = None;
            while j < bytes.len() {
                if bytes[j] == 0xFF {
                    let ff_start = j;
                    while j < bytes.len() && bytes[j] == 0xFF {
                        j += 1;
                    }
                    if j >= bytes.len() {
                        return None;
                    }
                    let next_m = bytes[j];
                    if next_m == 0x00 || (0xD0..=0xD7).contains(&next_m) {
                        j += 1;
                        continue;
                    }
                    found_next = Some(ff_start);
                    break;
                }
                j += 1;
            }
            let next_pos = found_next?;
            out.extend_from_slice(&bytes[seg_end..next_pos]);
            i = next_pos;
            continue;
        }

        let keep_seg = match marker {
            0xE0 => !payload.starts_with(b"JFXX\0"), // Keep JFIF, drop JFXX thumbnail.
            0xE2 => payload.starts_with(b"ICC_PROFILE\0"), // Strictly ICC only.
            0xEE => true, // Adobe color transform.
            0xE1 | 0xE3..=0xED | 0xEF | 0xFE => false,
            _ => true,
        };
        if keep_seg {
            out.extend_from_slice(&bytes[marker_start..seg_end]);
        }
        i = seg_end;
    }
    None
}

/// Losslessly strips PNG metadata chunks (`tEXt`, `iTXt`, `zTXt`, `eXIf`, `tIME`) keeping image & color chunks verbatim.
pub fn strip_png_metadata_lossless(bytes: &[u8]) -> Option<Vec<u8>> {
    const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 8 || &bytes[..8] != PNG_SIG {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(PNG_SIG);
    let mut i = 8usize;
    let mut saw_iend = false;
    while i + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
        let ctype = &bytes[i + 4..i + 8];
        let chunk_end = i.checked_add(12)?.checked_add(len)?;
        if chunk_end > bytes.len() {
            return None;
        }
        let drop_chunk = matches!(ctype, b"tEXt" | b"iTXt" | b"zTXt" | b"eXIf" | b"tIME");
        if !drop_chunk {
            out.extend_from_slice(&bytes[i..chunk_end]);
        }
        i = chunk_end;
        if ctype == b"IEND" {
            saw_iend = true;
            break;
        }
    }
    saw_iend.then_some(out)
}

/// Losslessly strips GIF Comment (0xFE) and XMP Application Extensions without re-encoding pixels.
pub fn strip_gif_metadata_lossless(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 14 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
        return None;
    }
    let packed = bytes[10];
    let gct_len = if packed & 0x80 != 0 {
        3usize * (1usize << ((packed & 0x07) + 1))
    } else {
        0
    };
    let header_end = 13usize.checked_add(gct_len)?;
    if header_end > bytes.len() {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..header_end]);
    let mut i = header_end;

    let skip_sub_blocks = |buf: &[u8], mut p: usize| -> Option<usize> {
        loop {
            let sz = *buf.get(p)? as usize;
            p += 1;
            if sz == 0 {
                return Some(p);
            }
            p = p.checked_add(sz)?;
            if p > buf.len() {
                return None;
            }
        }
    };

    while i < bytes.len() {
        match bytes[i] {
            0x3B => {
                out.push(0x3B);
                return Some(out);
            }
            0x21 => {
                let start = i;
                let label = *bytes.get(i + 1)?;
                if label == 0xFE {
                    // Comment Extension — skip entirely.
                    i = skip_sub_blocks(bytes, i + 2)?;
                } else if label == 0xFF {
                    // Application Extension — inspect 11-byte app identifier.
                    let block_len = *bytes.get(i + 2)? as usize;
                    let id_start = i + 3;
                    let id_end = id_start.checked_add(block_len)?;
                    if id_end > bytes.len() {
                        return None;
                    }
                    let app_id = &bytes[id_start..id_end];
                    let next = skip_sub_blocks(bytes, id_end)?;
                    if app_id != b"XMP DataXMP" && !app_id.starts_with(b"XMP ") {
                        out.extend_from_slice(&bytes[start..next]);
                    }
                    i = next;
                } else {
                    let next = skip_sub_blocks(bytes, i + 2)?;
                    out.extend_from_slice(&bytes[start..next]);
                    i = next;
                }
            }
            0x2C => {
                let start = i;
                if i + 10 > bytes.len() {
                    return None;
                }
                let l_packed = bytes[i + 9];
                let lct_len = if l_packed & 0x80 != 0 {
                    3usize * (1usize << ((l_packed & 0x07) + 1))
                } else {
                    0
                };
                // 10-byte descriptor + LCT + 1-byte LZW min code size + data sub-blocks.
                let data_start = i.checked_add(10)?.checked_add(lct_len)?.checked_add(1)?;
                let next = skip_sub_blocks(bytes, data_start)?;
                out.extend_from_slice(&bytes[start..next]);
                i = next;
            }
            _ => return None,
        }
    }
    None
}

/// Losslessly strips `EXIF` and `XMP ` chunks from a RIFF WebP container and clears VP8X flags.
pub fn strip_webp_metadata_lossless(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[0..12]);
    let mut i = 12usize;
    let mut stripped_exif = false;
    let mut stripped_xmp = false;
    while i + 8 <= bytes.len() {
        let fourcc = &bytes[i..i + 4];
        let payload_len = u32::from_le_bytes([bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7]]) as usize;
        let padded = payload_len.checked_add(payload_len & 1)?;
        let chunk_end = i.checked_add(8)?.checked_add(padded)?;
        if chunk_end > bytes.len() {
            return None;
        }
        if fourcc == b"EXIF" {
            stripped_exif = true;
        } else if fourcc == b"XMP " {
            stripped_xmp = true;
        } else {
            out.extend_from_slice(&bytes[i..chunk_end]);
        }
        i = chunk_end;
    }
    if out.len() <= 12 {
        return None;
    }
    // Clear EXIF (bit 3) and XMP (bit 2) flags in VP8X header if present.
    if out.len() >= 30 && &out[12..16] == b"VP8X" {
        let mut flags = out[20];
        if stripped_exif {
            flags &= !(1 << 3);
        }
        if stripped_xmp {
            flags &= !(1 << 2);
        }
        out[20] = flags;
    }
    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Some(out)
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

    if out_ext == "jpg" {
        let orient = read_exif_orientation(input)?;
        if orient == Orientation::NoTransforms {
            let raw = fs::read(input).map_err(|e| e.to_string())?;
            if let Some(stripped) = strip_jpeg_metadata_lossless(&raw) {
                crate::state::write_file_atomic(&out_path, &stripped)?;
                return Ok(out_path);
            }
        }
    }

    if out_ext == "webp" && read_exif_orientation(input).ok() == Some(Orientation::NoTransforms) {
        if let Ok(raw) = fs::read(input) {
            if let Some(stripped) = strip_webp_metadata_lossless(&raw) {
                crate::state::write_file_atomic(&out_path, &stripped)?;
                return Ok(out_path);
            }
        }
    }

    if out_ext == "png" && read_exif_orientation(input).ok() == Some(Orientation::NoTransforms) {
        if let Ok(raw) = fs::read(input) {
            if let Some(stripped) = strip_png_metadata_lossless(&raw) {
                crate::state::write_file_atomic(&out_path, &stripped)?;
                return Ok(out_path);
            }
        }
    }

    if out_ext == "gif" {
        if let Ok(raw) = fs::read(input) {
            if let Some(stripped) = strip_gif_metadata_lossless(&raw) {
                crate::state::write_file_atomic(&out_path, &stripped)?;
                return Ok(out_path);
            }
        }
        // Fallback re-encode preserving loop count, delays, and binary alpha.
        let repeat = read_gif_repeat(input);
        if let Ok(dec) = super::open_gif_decoder_bounded(input) {
            let mut iter = dec.into_frames();
            if let (Some(Ok(f1)), Some(Ok(f2))) = (iter.next(), iter.next()) {
                let w_u16 = f1.buffer().width().clamp(1, u16::MAX as u32) as u16;
                let h_u16 = f1.buffer().height().clamp(1, u16::MAX as u32) as u16;
                let tmp_path = out_dir.join(format!(".hustfy-strip-{}.tmp.gif", Uuid::new_v4()));
                let f = File::create(&tmp_path).map_err(|e| e.to_string())?;
                let mut enc = match gif::Encoder::new(f, w_u16, h_u16, &[]) {
                    Ok(e) => e,
                    Err(e) => {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(e.to_string());
                    }
                };
                if let Some(rep) = repeat {
                    if let Err(e) = enc.set_repeat(rep) {
                        drop(enc);
                        let _ = fs::remove_file(&tmp_path);
                        return Err(e.to_string());
                    }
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
                    let delay_cs = normalize_gif_delay_cs(num.checked_div(den).unwrap_or(0));
                    let mut px = fr.into_buffer().into_raw();
                    clamp_gif_frame_alpha(&mut px);
                    let mut gf = gif::Frame::from_rgba_speed(w_u16, h_u16, &mut px, 10);
                    gf.delay = delay_cs;
                    gf.dispose = gif::DisposalMethod::Background;
                    if let Err(e) = enc.write_frame(&gf) {
                        write_res = Err(e.to_string());
                        break;
                    }
                }
                let finish_res = enc
                    .into_inner()
                    .map(drop)
                    .map_err(|e| format!("Failed to finalize GIF: {}", e));
                if let Err(e) = write_res.and(finish_res) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e);
                }
                crate::state::replace_file_atomic(&tmp_path, &out_path)?;
                return Ok(out_path);
            }
        }
    }

    let img = load_image_oriented(input)?;
    save_image_hq(&img, &out_path, out_ext, 95)?;
    Ok(out_path)
}

/// Estimates exact encoded byte size for Compress & Optimize (Quality mode).
pub fn estimate_compress_bytes(
    img: &DynamicImage,
    src_ext: &str,
    format_override: Option<&str>,
    quality: u8,
) -> Result<u64, String> {
    let norm_src = match src_ext.trim().to_ascii_lowercase().as_str() {
        "jpeg" => "jpg",
        "jpg" => "jpg",
        "png" => "png",
        "webp" => "webp",
        _ => "jpg",
    };
    let explicit_fmt = format_override
        .map(str::trim)
        .filter(|f| !f.is_empty() && !f.eq_ignore_ascii_case("original"));
    let target_ext = match explicit_fmt {
        Some(f) => f.to_ascii_lowercase(),
        None => norm_src.to_string(),
    };
    let q = quality.clamp(10, 100);
    if target_ext == "png" && q < 85 {
        let colors = ((q as f32 / 84.0) * 240.0).round().clamp(16.0, 256.0) as usize;
        let q_bytes = encode_quantized_png(img, colors)?.len() as u64;
        let l_bytes = encode_png_best(img)?.len() as u64;
        Ok(q_bytes.min(l_bytes))
    } else if target_ext == "png" {
        Ok(encode_png_best(img)?.len() as u64)
    } else if target_ext == "webp" {
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let tmp_path = std::env::temp_dir().join(format!("hustfy-est-{}.webp", Uuid::new_v4()));
        let _guard = RemoveOnDrop(tmp_path.clone());
        save_image_format(img, &tmp_path, "webp", q)?;
        fs::metadata(&tmp_path)
            .map(|m| m.len())
            .map_err(|e| format!("Failed to measure WebP estimate: {}", e))
    } else {
        Ok(encode_image_bytes(img, "jpg", q)?.len() as u64)
    }
}

#[cfg(test)]
mod v210_tests {
    use super::*;

    #[test]
    fn estimate_compress_bytes_matches_quality_and_png() {
        let mut buf = image::RgbImage::new(128, 128);
        for (x, y, px) in buf.enumerate_pixels_mut() {
            *px = image::Rgb([
                ((x * 3 + y * 5) % 256) as u8,
                (((x * 7) ^ (y * 11)) % 256) as u8,
                ((x * 13 + y * 2) % 256) as u8,
            ]);
        }
        let img = DynamicImage::ImageRgb8(buf);
        let q40 = estimate_compress_bytes(&img, "jpg", None, 40).unwrap();
        let q95 = estimate_compress_bytes(&img, "jpg", None, 95).unwrap();
        assert!(q40 > 0 && q40 < q95, "expected q40 ({q40}) < q95 ({q95})");
        let png_sz = estimate_compress_bytes(&img, "png", Some("png"), 90).unwrap();
        assert!(png_sz > 0);
    }

    #[test]
    fn v240_strip_webp_metadata_clears_exif_xmp_and_flags() {
        // Minimal synthetic RIFF/WEBP with VP8X (EXIF+XMP flags), VP8L chunk, EXIF chunk, and odd XMP chunk.
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(b"WEBP");
        // VP8X (10 bytes payload, flags = EXIF(8) | XMP(4))
        buf.extend_from_slice(b"VP8X");
        buf.extend_from_slice(&10u32.to_le_bytes());
        let mut vp8x = [0u8; 10];
        vp8x[0] = (1 << 3) | (1 << 2);
        buf.extend_from_slice(&vp8x);
        // Dummy VP8L (4 bytes)
        buf.extend_from_slice(b"VP8L");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&[0x2f, 0, 0, 0]);
        // EXIF (4 bytes)
        buf.extend_from_slice(b"EXIF");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(b"Exif");
        // Odd XMP (3 bytes + 1 padding byte)
        buf.extend_from_slice(b"XMP ");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(b"abc\0");
        let sz = (buf.len() - 8) as u32;
        buf[4..8].copy_from_slice(&sz.to_le_bytes());

        let cleaned = strip_webp_metadata_lossless(&buf).expect("should strip");
        assert!(!cleaned.windows(4).any(|w| w == b"EXIF" || w == b"XMP "));
        assert_eq!(cleaned[20] & ((1 << 3) | (1 << 2)), 0);
        let new_sz = u32::from_le_bytes([cleaned[4], cleaned[5], cleaned[6], cleaned[7]]) as usize;
        assert_eq!(new_sz, cleaned.len() - 8);
    }
}
