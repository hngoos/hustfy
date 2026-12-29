use super::{
    create_zip_from_entries, encode_image_bytes, image_output_path, load_image_oriented,
    save_image_hq, source_stem,
};
use image::codecs::gif::GifDecoder;
use image::imageops::{self, FilterType};
use image::{AnimationDecoder, DynamicImage, Rgba, RgbaImage};
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CombineLayout {
    Horizontal,
    Vertical,
    Grid(u32),
}

pub fn resize_image(
    input: &Path,
    out_dir: &Path,
    target_w: Option<u32>,
    target_h: Option<u32>,
    keep_aspect: bool,
    pct: Option<f32>,
    out_ext: Option<&str>,
) -> Result<PathBuf, String> {
    let src_ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "png".into());
    let final_ext = match out_ext {
        Some(e) if !e.is_empty() && e != "original" => e.to_ascii_lowercase(),
        _ => match src_ext.as_str() {
            "jpg" | "jpeg" => "jpg".into(),
            "png" | "webp" | "gif" | "bmp" | "tiff" => src_ext.clone(),
            _ => "png".into(),
        },
    };

    // Stream animated GIF frames when input & output are both GIF.
    if src_ext == "gif" && final_ext == "gif" {
        if let Ok(file) = File::open(input) {
            if let Ok(dec) = GifDecoder::new(BufReader::new(file)) {
                let mut iter = dec.into_frames();
                if let (Some(Ok(f1)), Some(Ok(f2))) = (iter.next(), iter.next()) {
                    let ow = f1.buffer().width();
                    let oh = f1.buffer().height();
                    let (nw, nh) =
                        compute_resized_dims(ow, oh, target_w, target_h, keep_aspect, pct);
                    let nw_u16 = nw.clamp(1, u16::MAX as u32) as u16;
                    let nh_u16 = nh.clamp(1, u16::MAX as u32) as u16;
                    let out_path = image_output_path(
                        out_dir,
                        &source_stem(input),
                        &format!("{}x{}", nw_u16, nh_u16),
                        "gif",
                    );
                    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
                    let mut f = File::create(&out_path).map_err(|e| e.to_string())?;
                    let mut enc = gif::Encoder::new(&mut f, nw_u16, nh_u16, &[])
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
                        let frame_buf = fr.into_buffer();
                        let has_alpha = frame_buf.pixels().any(|p| p[3] < 255);
                        let filter = if has_alpha {
                            FilterType::Triangle
                        } else {
                            FilterType::Lanczos3
                        };
                        let mut px = DynamicImage::ImageRgba8(frame_buf)
                            .resize_exact(nw_u16 as u32, nh_u16 as u32, filter)
                            .to_rgba8()
                            .into_raw();
                        let mut gf = gif::Frame::from_rgba_speed(nw_u16, nh_u16, &mut px, 12);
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
    let (nw, nh) =
        compute_resized_dims(img.width(), img.height(), target_w, target_h, keep_aspect, pct);
    let resized = img.resize_exact(nw, nh, FilterType::Lanczos3);
    let out_path = image_output_path(
        out_dir,
        &source_stem(input),
        &format!("{}x{}", nw, nh),
        &final_ext,
    );
    save_image_hq(&resized, &out_path, &final_ext, 95)?;
    Ok(out_path)
}

pub fn compute_resized_dims(
    orig_w: u32,
    orig_h: u32,
    target_w: Option<u32>,
    target_h: Option<u32>,
    keep_aspect: bool,
    pct: Option<f32>,
) -> (u32, u32) {
    let ow = orig_w.max(1);
    let oh = orig_h.max(1);
    let cap_prop = |mut rw: f64, mut rh: f64| -> (u32, u32) {
        rw = rw.round().max(1.0);
        rh = rh.round().max(1.0);
        let max_edge = rw.max(rh);
        if max_edge > 16_384.0 {
            let cap = 16_384.0 / max_edge;
            rw = (rw * cap).round().max(1.0);
            rh = (rh * cap).round().max(1.0);
        }
        (rw.min(16_384.0) as u32, rh.min(16_384.0) as u32)
    };
    if let Some(p) = pct {
        let factor = (p / 100.0).clamp(0.01, 16.0) as f64;
        return cap_prop(ow as f64 * factor, oh as f64 * factor);
    }
    match (target_w.filter(|&v| v > 0), target_h.filter(|&v| v > 0)) {
        (Some(w), Some(h)) if keep_aspect => {
            let scale = (w as f64 / ow as f64).min(h as f64 / oh as f64);
            cap_prop(ow as f64 * scale, oh as f64 * scale)
        }
        (Some(w), Some(h)) => (w.min(16_384), h.min(16_384)),
        (Some(w), None) => {
            let scale = w as f64 / ow as f64;
            cap_prop(w as f64, oh as f64 * scale)
        }
        (None, Some(h)) => {
            let scale = h as f64 / oh as f64;
            cap_prop(ow as f64 * scale, h as f64)
        }
        (None, None) => (ow, oh),
    }
}

pub fn apply_crop_img(
    img: &DynamicImage,
    norm_x: f32,
    norm_y: f32,
    norm_w: f32,
    norm_h: f32,
    circle: bool,
) -> DynamicImage {
    let iw = img.width().max(1);
    let ih = img.height().max(1);
    let nx = norm_x.clamp(0.0, 1.0);
    let ny = norm_y.clamp(0.0, 1.0);
    let nw = norm_w.clamp(0.0, 1.0 - nx);
    let nh = norm_h.clamp(0.0, 1.0 - ny);

    let x = ((nx * iw as f32).round() as u32).min(iw - 1);
    let y = ((ny * ih as f32).round() as u32).min(ih - 1);
    let w = ((nw * iw as f32).round().max(1.0) as u32).min(iw - x);
    let h = ((nh * ih as f32).round().max(1.0) as u32).min(ih - y);

    let mut cropped = img.crop_imm(x, y, w, h).to_rgba8();
    if circle {
        let cx = w as f32 / 2.0;
        let cy = h as f32 / 2.0;
        let rx = cx.max(1.0);
        let ry = cy.max(1.0);
        for (px_x, px_y, px) in cropped.enumerate_pixels_mut() {
            let dx = (px_x as f32 + 0.5 - cx) / rx;
            let dy = (px_y as f32 + 0.5 - cy) / ry;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist >= 1.0 {
                px[3] = 0;
            } else if dist > 0.97 {
                // Smooth 3% anti-aliased edge feather.
                let t = (1.0 - dist) / 0.03;
                px[3] = (px[3] as f32 * t.clamp(0.0, 1.0)).round() as u8;
            }
        }
    }
    DynamicImage::ImageRgba8(cropped)
}

#[allow(clippy::too_many_arguments)]
pub fn crop_image(
    input: &Path,
    out_dir: &Path,
    norm_x: f32,
    norm_y: f32,
    norm_w: f32,
    norm_h: f32,
    circle: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let cropped = apply_crop_img(&img, norm_x, norm_y, norm_w, norm_h, circle);
    let final_ext = if circle { "png" } else { out_ext };
    let suffix = if circle { "circle" } else { "cropped" };
    let out_path = image_output_path(out_dir, &source_stem(input), suffix, final_ext);
    save_image_hq(&cropped, &out_path, final_ext, 95)?;
    Ok(out_path)
}

pub fn rotate_flip_image(
    input: &Path,
    out_dir: &Path,
    rotate_deg: i32,
    flip_h: bool,
    flip_v: bool,
    out_ext: Option<&str>,
) -> Result<PathBuf, String> {
    let norm_deg = rotate_deg.rem_euclid(360);
    let src_ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "png".into());
    let final_ext = match out_ext {
        Some(e) if !e.is_empty() && e != "original" => e.to_ascii_lowercase(),
        _ => match src_ext.as_str() {
            "jpg" | "jpeg" => "jpg".into(),
            "png" | "webp" | "gif" | "bmp" | "tiff" => src_ext.clone(),
            _ => "png".into(),
        },
    };

    if src_ext == "gif" && final_ext == "gif" {
        if let Ok(file) = File::open(input) {
            if let Ok(dec) = GifDecoder::new(BufReader::new(file)) {
                let mut iter = dec.into_frames();
                if let (Some(Ok(f1)), Some(Ok(f2))) = (iter.next(), iter.next()) {
                    let out_path =
                        image_output_path(out_dir, &source_stem(input), "rotated", "gif");
                    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
                    let first_transformed =
                        transform_frame(f1.buffer().clone(), norm_deg, flip_h, flip_v);
                    let w_u16 = first_transformed.width().clamp(1, u16::MAX as u32) as u16;
                    let h_u16 = first_transformed.height().clamp(1, u16::MAX as u32) as u16;
                    let mut f = File::create(&out_path).map_err(|e| e.to_string())?;
                    let mut enc = gif::Encoder::new(&mut f, w_u16, h_u16, &[])
                        .map_err(|e| e.to_string())?;
                    if let Err(e) = enc.set_repeat(gif::Repeat::Infinite) {
                        drop(enc);
                        let _ = fs::remove_file(&out_path);
                        return Err(e.to_string());
                    }
                    let mut write_res = Ok(());
                    for (idx, fr_res) in [Ok(f1), Ok(f2)].into_iter().chain(iter).enumerate() {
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
                        let mut px = if idx == 0 {
                            first_transformed.clone().into_raw()
                        } else {
                            transform_frame(fr.into_buffer(), norm_deg, flip_h, flip_v).into_raw()
                        };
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

    let mut img = load_image_oriented(input)?;
    img = match norm_deg {
        90 => img.rotate90(),
        180 => img.rotate180(),
        270 => img.rotate270(),
        _ => img,
    };
    if flip_h {
        img = img.fliph();
    }
    if flip_v {
        img = img.flipv();
    }
    let out_path = image_output_path(out_dir, &source_stem(input), "rotated", &final_ext);
    save_image_hq(&img, &out_path, &final_ext, 95)?;
    Ok(out_path)
}

fn transform_frame(buf: RgbaImage, norm_deg: i32, flip_h: bool, flip_v: bool) -> RgbaImage {
    let mut img = DynamicImage::ImageRgba8(buf);
    img = match norm_deg {
        90 => img.rotate90(),
        180 => img.rotate180(),
        270 => img.rotate270(),
        _ => img,
    };
    if flip_h {
        img = img.fliph();
    }
    if flip_v {
        img = img.flipv();
    }
    img.to_rgba8()
}

fn catmull_rom_weight(t: f32) -> f32 {
    let a = t.abs();
    if a <= 1.0 {
        1.5 * a * a * a - 2.5 * a * a + 1.0
    } else if a < 2.0 {
        -0.5 * a * a * a + 2.5 * a * a - 4.0 * a + 2.0
    } else {
        0.0
    }
}

fn sample_bicubic(src: &RgbaImage, sx: f32, sy: f32) -> Rgba<u8> {
    let w = src.width() as i32;
    let h = src.height() as i32;
    if sx < 0.0 || sy < 0.0 || sx > (w - 1) as f32 || sy > (h - 1) as f32 {
        return Rgba([0, 0, 0, 0]);
    }
    let ix = sx.floor() as i32;
    let iy = sy.floor() as i32;
    let fx = sx - ix as f32;
    let fy = sy - iy as f32;

    let mut acc_rgb = [0.0f32; 3];
    let mut acc_a = 0.0f32;
    for j in -1..=2 {
        let wy = catmull_rom_weight(j as f32 - fy);
        let py = (iy + j).clamp(0, h - 1) as u32;
        for i in -1..=2 {
            let wx = catmull_rom_weight(i as f32 - fx);
            let px = (ix + i).clamp(0, w - 1) as u32;
            let weight = wx * wy;
            let p = src.get_pixel(px, py).0;
            let a = p[3] as f32 / 255.0;
            acc_rgb[0] += p[0] as f32 * a * weight;
            acc_rgb[1] += p[1] as f32 * a * weight;
            acc_rgb[2] += p[2] as f32 * a * weight;
            acc_a += a * weight;
        }
    }
    let out_a = acc_a.clamp(0.0, 1.0);
    if out_a <= 1e-4 {
        return Rgba([0, 0, 0, 0]);
    }
    Rgba([
        (acc_rgb[0] / out_a).round().clamp(0.0, 255.0) as u8,
        (acc_rgb[1] / out_a).round().clamp(0.0, 255.0) as u8,
        (acc_rgb[2] / out_a).round().clamp(0.0, 255.0) as u8,
        (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
    ])
}

pub fn apply_straighten_img(img: &DynamicImage, angle_deg: f32, auto_crop: bool) -> DynamicImage {
    let clamped = angle_deg.clamp(-45.0, 45.0);
    if clamped.abs() < 0.05 {
        return img.clone();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let rad = clamped.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let abs_cos = cos_a.abs();
    let abs_sin = sin_a.abs();

    let mut dst_w = (w as f32 * abs_cos + h as f32 * abs_sin).round().max(1.0) as u32;
    let mut dst_h = (w as f32 * abs_sin + h as f32 * abs_cos).round().max(1.0) as u32;

    if auto_crop {
        // Largest axis-aligned rectangle fitting inside the rotated source image.
        let wf = w as f32;
        let hf = h as f32;
        let (long_s, short_s) = if wf >= hf { (wf, hf) } else { (hf, wf) };
        let (crop_w, crop_h) = if short_s <= 2.0 * abs_sin * abs_cos * long_s || abs_sin < 1e-4 {
            let x = 0.5 * short_s;
            let cw = if wf >= hf { x / abs_sin.max(1e-4) } else { x / abs_cos.max(1e-4) };
            let ch = if wf >= hf { x / abs_cos.max(1e-4) } else { x / abs_sin.max(1e-4) };
            (cw.min(wf), ch.min(hf))
        } else {
            let cos_2a = abs_cos * abs_cos - abs_sin * abs_sin;
            if cos_2a.abs() > 1e-3 {
                let cw = (wf * abs_cos - hf * abs_sin) / cos_2a;
                let ch = (hf * abs_cos - wf * abs_sin) / cos_2a;
                (cw.max(1.0), ch.max(1.0))
            } else {
                let side = short_s / std::f32::consts::SQRT_2;
                (side, side)
            }
        };
        dst_w = crop_w.round().clamp(1.0, dst_w as f32) as u32;
        dst_h = crop_h.round().clamp(1.0, dst_h as f32) as u32;
    }

    let cx = (w.saturating_sub(1)) as f32 * 0.5;
    let cy = (h.saturating_sub(1)) as f32 * 0.5;
    let dcx = (dst_w.saturating_sub(1)) as f32 * 0.5;
    let dcy = (dst_h.saturating_sub(1)) as f32 * 0.5;
    let max_x = (w.saturating_sub(1)) as f32;
    let max_y = (h.saturating_sub(1)) as f32;

    let mut out = RgbaImage::new(dst_w, dst_h);
    for (x, y, px) in out.enumerate_pixels_mut() {
        let dx = x as f32 - dcx;
        let dy = y as f32 - dcy;
        let mut sx = dx * cos_a + dy * sin_a + cx;
        let mut sy = -dx * sin_a + dy * cos_a + cy;
        if auto_crop {
            sx = sx.clamp(0.0, max_x);
            sy = sy.clamp(0.0, max_y);
        }
        *px = sample_bicubic(&rgba, sx, sy);
    }
    DynamicImage::ImageRgba8(out)
}

pub fn straighten_image(
    input: &Path,
    out_dir: &Path,
    angle_deg: f32,
    auto_crop: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let out = apply_straighten_img(&img, angle_deg, auto_crop);
    let out_path = image_output_path(out_dir, &source_stem(input), "straight", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
}

pub fn split_image_grid(
    input: &Path,
    out_dir: &Path,
    rows: u32,
    cols: u32,
    tile_ext: &str,
) -> Result<PathBuf, String> {
    let r = rows.clamp(1, 6);
    let c = cols.clamp(1, 6);
    let img = load_image_oriented(input)?;
    let iw = img.width();
    let ih = img.height();
    let ext = tile_ext.trim_start_matches('.').to_ascii_lowercase();
    let mut entries = Vec::with_capacity((r * c) as usize);

    for row_i in 0..r {
        let y0 = (row_i * ih) / r;
        let y1 = ((row_i + 1) * ih) / r;
        let th = y1.saturating_sub(y0).max(1);
        for col_i in 0..c {
            let x0 = (col_i * iw) / c;
            let x1 = ((col_i + 1) * iw) / c;
            let tw = x1.saturating_sub(x0).max(1);
            let tile = img.crop_imm(x0, y0, tw, th);
            let bytes = encode_image_bytes(&tile, &ext, 95)?;
            let name = format!("tile_r{}_c{}.{}", row_i + 1, col_i + 1, ext);
            entries.push((name, bytes));
        }
    }

    let out_zip = image_output_path(
        out_dir,
        &source_stem(input),
        &format!("grid_{}x{}", r, c),
        "zip",
    );
    create_zip_from_entries(&out_zip, entries)?;
    Ok(out_zip)
}

pub fn combine_images(
    inputs: &[PathBuf],
    out_dir: &Path,
    layout: CombineLayout,
    spacing: u32,
    bg: [u8; 4],
    out_ext: &str,
) -> Result<PathBuf, String> {
    if inputs.is_empty() {
        return Err("Select at least one image to combine".into());
    }
    let mut imgs = Vec::with_capacity(inputs.len());
    for p in inputs {
        imgs.push(load_image_oriented(p)?);
    }

    let gap = spacing.min(200);
    let (canvas_w, canvas_h, positions): (u32, u32, Vec<(i64, i64)>) = match layout {
        CombineLayout::Horizontal => {
            let max_h = imgs.iter().map(|i| i.height()).max().unwrap_or(1);
            let mut x = 0u32;
            let mut pos = Vec::with_capacity(imgs.len());
            for (idx, img) in imgs.iter().enumerate() {
                if idx > 0 {
                    x += gap;
                }
                let y = (max_h - img.height()) / 2;
                pos.push((x as i64, y as i64));
                x += img.width();
            }
            (x.max(1), max_h.max(1), pos)
        }
        CombineLayout::Vertical => {
            let max_w = imgs.iter().map(|i| i.width()).max().unwrap_or(1);
            let mut y = 0u32;
            let mut pos = Vec::with_capacity(imgs.len());
            for (idx, img) in imgs.iter().enumerate() {
                if idx > 0 {
                    y += gap;
                }
                let x = (max_w - img.width()) / 2;
                pos.push((x as i64, y as i64));
                y += img.height();
            }
            (max_w.max(1), y.max(1), pos)
        }
        CombineLayout::Grid(cols_raw) => {
            let cols = (cols_raw.clamp(1, 12) as usize).min(imgs.len().max(1));
            let rows = imgs.len().div_ceil(cols);
            let cell_w = imgs.iter().map(|i| i.width()).max().unwrap_or(1);
            let cell_h = imgs.iter().map(|i| i.height()).max().unwrap_or(1);
            let total_w = (cols as u32) * cell_w + (cols.saturating_sub(1) as u32) * gap;
            let total_h = (rows as u32) * cell_h + (rows.saturating_sub(1) as u32) * gap;
            let mut pos = Vec::with_capacity(imgs.len());
            for (idx, img) in imgs.iter().enumerate() {
                let r = (idx / cols) as u32;
                let c = (idx % cols) as u32;
                let x = c * (cell_w + gap) + (cell_w - img.width()) / 2;
                let y = r * (cell_h + gap) + (cell_h - img.height()) / 2;
                pos.push((x as i64, y as i64));
            }
            (total_w.max(1), total_h.max(1), pos)
        }
    };

    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, Rgba(bg));
    for (img, (x, y)) in imgs.iter().zip(positions) {
        imageops::overlay(&mut canvas, &img.to_rgba8(), x, y);
    }
    let stem = source_stem(&inputs[0]);
    let out_path = image_output_path(out_dir, &stem, "combined", out_ext);
    save_image_hq(&DynamicImage::ImageRgba8(canvas), &out_path, out_ext, 95)?;
    Ok(out_path)
}
