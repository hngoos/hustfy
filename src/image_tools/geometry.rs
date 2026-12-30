use super::{
    check_cancel, check_canvas_budget, create_zip_from_entries, encode_image_bytes,
    has_transparency, image_output_path, load_image_oriented, resize_premultiplied, save_image_hq,
    source_stem,
};
use image::imageops::{self, FilterType};
use image::{AnimationDecoder, DynamicImage, ImageDecoder, Rgba, RgbaImage};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CombineLayout {
    Horizontal,
    Vertical,
    Grid(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeMode {
    Fit,
    Fill,
    Stretch,
}

impl ResizeMode {
    pub const ALL: &'static [ResizeMode] = &[Self::Fit, Self::Fill, Self::Stretch];
    pub fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit",
            Self::Fill => "Fill (Crop)",
            Self::Stretch => "Stretch",
        }
    }
}

fn skip_gif_sub_blocks<R: Read>(r: &mut R, budget: &mut usize) -> Result<(), ()> {
    let mut len_buf = [0u8; 1];
    loop {
        if r.read_exact(&mut len_buf).is_err() {
            return Err(());
        }
        let n = len_buf[0] as usize;
        if n == 0 {
            return Ok(());
        }
        if n + 1 > *budget {
            return Err(());
        }
        *budget -= n + 1;
        let mut sink = [0u8; 255];
        if r.read_exact(&mut sink[..n]).is_err() {
            return Err(());
        }
    }
}

/// Reads the NETSCAPE2.0 / ANIMEXTS1.0 loop count by streaming GIF blocks (no 64 KB substring cutoff).
/// Returns `None` when no loop extension exists (play once), since `gif::Repeat::Finite(0)` encodes as infinite.
pub fn read_gif_repeat(path: &Path) -> Option<gif::Repeat> {
    let mut f = File::open(path).ok()?;
    let mut hdr = [0u8; 13];
    if f.read_exact(&mut hdr).is_err() || !hdr.starts_with(b"GIF") {
        return None;
    }
    let mut budget = 16usize * 1024 * 1024;
    let gct_packed = hdr[10];
    if (gct_packed & 0x80) != 0 {
        let gct_bytes = 3usize * (1usize << ((gct_packed & 0x07) + 1));
        if gct_bytes > budget {
            return None;
        }
        budget -= gct_bytes;
        let mut skip = vec![0u8; gct_bytes];
        if f.read_exact(&mut skip).is_err() {
            return None;
        }
    }
    let mut tag = [0u8; 1];
    for _ in 0..100_000 {
        if budget == 0 || f.read_exact(&mut tag).is_err() {
            return None;
        }
        budget -= 1;
        match tag[0] {
            0x3B => return None,
            0x21 => {
                let mut label = [0u8; 1];
                if f.read_exact(&mut label).is_err() {
                    return None;
                }
                if label[0] == 0xFF {
                    let mut bsize = [0u8; 1];
                    if f.read_exact(&mut bsize).is_err() {
                        return None;
                    }
                    let n = bsize[0] as usize;
                    let mut app_id = vec![0u8; n];
                    if n > budget || f.read_exact(&mut app_id).is_err() {
                        return None;
                    }
                    budget -= n;
                    let is_netscape = n == 11
                        && (app_id.as_slice() == b"NETSCAPE2.0"
                            || app_id.as_slice() == b"ANIMEXTS1.0");
                    if is_netscape {
                        let mut sub_len = [0u8; 1];
                        if f.read_exact(&mut sub_len).is_err() {
                            return None;
                        }
                        let sn = sub_len[0] as usize;
                        if sn == 0 {
                            continue;
                        }
                        let mut sub = vec![0u8; sn];
                        if sn > budget || f.read_exact(&mut sub).is_err() {
                            return None;
                        }
                        budget -= sn;
                        if sn >= 3 && sub[0] == 0x01 {
                            let count = u16::from_le_bytes([sub[1], sub[2]]);
                            return Some(if count == 0 {
                                gif::Repeat::Infinite
                            } else {
                                gif::Repeat::Finite(count)
                            });
                        }
                        skip_gif_sub_blocks(&mut f, &mut budget).ok()?;
                    } else {
                        skip_gif_sub_blocks(&mut f, &mut budget).ok()?;
                    }
                } else {
                    skip_gif_sub_blocks(&mut f, &mut budget).ok()?;
                }
            }
            0x2C => {
                let mut desc = [0u8; 9];
                if f.read_exact(&mut desc).is_err() {
                    return None;
                }
                let lct_packed = desc[8];
                if (lct_packed & 0x80) != 0 {
                    let lct_bytes = 3usize * (1usize << ((lct_packed & 0x07) + 1));
                    if lct_bytes > budget {
                        return None;
                    }
                    budget -= lct_bytes;
                    let mut skip = vec![0u8; lct_bytes];
                    if f.read_exact(&mut skip).is_err() {
                        return None;
                    }
                }
                let mut lzw_min = [0u8; 1];
                if f.read_exact(&mut lzw_min).is_err() {
                    return None;
                }
                skip_gif_sub_blocks(&mut f, &mut budget).ok()?;
            }
            _ => return None,
        }
    }
    None
}

pub fn normalize_gif_delay_cs(delay_ms: u32) -> u16 {
    let cs = (delay_ms as f32 / 10.0).round() as u32;
    if cs <= 1 {
        10 // Browser standard for 0-1 cs GIF frames is 100ms (10 cs).
    } else {
        cs.min(u16::MAX as u32) as u16
    }
}

pub fn clamp_gif_frame_alpha(rgba: &mut [u8]) {
    // gif::Frame::from_rgba_speed treats any alpha != 0 as fully opaque, creating dark halos.
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] < 128 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 0;
        } else {
            px[3] = 255;
        }
    }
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
    let mode = if keep_aspect {
        ResizeMode::Fit
    } else {
        ResizeMode::Stretch
    };
    resize_image_ex(
        input, out_dir, target_w, target_h, mode, pct, false, out_ext, None,
    )
}

fn apply_resize_mode(
    img: &DynamicImage,
    target_w: Option<u32>,
    target_h: Option<u32>,
    mode: ResizeMode,
    pct: Option<f32>,
    no_upscale: bool,
) -> Result<DynamicImage, String> {
    let ow = img.width().max(1);
    let oh = img.height().max(1);
    if mode == ResizeMode::Fill {
        if let (Some(tw), Some(th)) = (target_w.filter(|&v| v > 0), target_h.filter(|&v| v > 0)) {
            let mut dst_w = tw.min(super::MAX_CANVAS_DIM);
            let mut dst_h = th.min(super::MAX_CANVAS_DIM);
            if no_upscale && (dst_w > ow || dst_h > oh) {
                let s = (ow as f64 / dst_w as f64).min(oh as f64 / dst_h as f64);
                dst_w = ((dst_w as f64 * s).round().max(1.0) as u32).min(ow);
                dst_h = ((dst_h as f64 * s).round().max(1.0) as u32).min(oh);
            }
            check_canvas_budget(dst_w, dst_h)?;
            let scale = (dst_w as f64 / ow as f64).max(dst_h as f64 / oh as f64);
            let sw = (ow as f64 * scale).round().max(dst_w as f64) as u32;
            let sh = (oh as f64 * scale).round().max(dst_h as f64) as u32;
            if sw > super::MAX_CANVAS_DIM || sh > super::MAX_CANVAS_DIM || (sw as u64) * (sh as u64) > super::MAX_CANVAS_PIXELS {
                return Err(format!("Intermediate fill resize {}×{} exceeds safety limit.", sw, sh));
            }
            let scaled = resize_premultiplied(img, sw, sh, FilterType::Lanczos3);
            let cx = sw.saturating_sub(dst_w) / 2;
            let cy = sh.saturating_sub(dst_h) / 2;
            return Ok(scaled.crop_imm(cx, cy, dst_w, dst_h));
        }
    }
    let keep_aspect = mode != ResizeMode::Stretch;
    let (mut nw, mut nh) = compute_resized_dims(ow, oh, target_w, target_h, keep_aspect, pct);
    if no_upscale && (nw > ow || nh > oh) {
        if keep_aspect {
            let s = (ow as f64 / nw as f64).min(oh as f64 / nh as f64).min(1.0);
            nw = ((nw as f64 * s).round().max(1.0) as u32).min(ow);
            nh = ((nh as f64 * s).round().max(1.0) as u32).min(oh);
        } else {
            nw = nw.min(ow);
            nh = nh.min(oh);
        }
    }
    check_canvas_budget(nw, nh)?;
    Ok(resize_premultiplied(img, nw, nh, FilterType::Lanczos3))
}

#[allow(clippy::too_many_arguments)]
pub fn resize_image_ex(
    input: &Path,
    out_dir: &Path,
    target_w: Option<u32>,
    target_h: Option<u32>,
    mode: ResizeMode,
    pct: Option<f32>,
    no_upscale: bool,
    out_ext: Option<&str>,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
    let src_ext = input
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "png".into());
    let final_ext = match out_ext {
        Some(e) if !e.is_empty() && e != "original" => e.to_ascii_lowercase(),
        _ => match src_ext.as_str() {
            "jpg" | "jpeg" => "jpg".into(),
            "tif" => "tif".into(),
            "png" | "webp" | "gif" | "bmp" | "tiff" => src_ext.clone(),
            _ => "png".into(),
        },
    };

    // Stream animated GIF frames when input & output are both GIF.
    if src_ext == "gif" && final_ext == "gif" {
        let dec = super::open_gif_decoder_bounded(input)?;
        let mut iter = dec.into_frames();
        let f1_opt = iter.next();
        let f2_opt = if matches!(f1_opt, Some(Ok(_))) {
            iter.next()
        } else {
            None
        };
        let f1 = match f1_opt {
            Some(Ok(fr)) => Some(fr),
            Some(Err(e)) => return Err(format!("Failed to decode GIF frame: {}", e)),
            None => None,
        };
        let f2 = match f2_opt {
            Some(Ok(fr)) => Some(fr),
            Some(Err(e)) => return Err(format!("Failed to decode GIF frame: {}", e)),
            None => None,
        };
        if let (Some(f1), Some(f2)) = (f1, f2) {
            let repeat = read_gif_repeat(input);
            let first_resized = apply_resize_mode(
                &DynamicImage::ImageRgba8(f1.buffer().clone()),
                target_w,
                target_h,
                mode,
                pct,
                no_upscale,
            )?;
            let nw_u16 = first_resized.width().clamp(1, u16::MAX as u32) as u16;
            let nh_u16 = first_resized.height().clamp(1, u16::MAX as u32) as u16;
            let out_path = image_output_path(
                out_dir,
                &source_stem(input),
                &format!("{}x{}", nw_u16, nh_u16),
                "gif",
            );
            fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
            let tmp_path = out_dir.join(format!(".hustfy-{}.gif.tmp", Uuid::new_v4()));
            let f = File::create(&tmp_path).map_err(|e| e.to_string())?;
            let mut enc = match gif::Encoder::new(f, nw_u16, nh_u16, &[]) {
                Ok(e) => e,
                Err(e) => {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e.to_string());
                }
            };
            let mut write_res = match repeat {
                Some(rep) => enc.set_repeat(rep).map_err(|e| e.to_string()),
                None => Ok(()),
            };
            if write_res.is_ok() {
                for (idx, fr_res) in [Ok(f1), Ok(f2)].into_iter().chain(iter).enumerate() {
                    if let Err(e) = check_cancel(cancel) {
                        write_res = Err(e);
                        break;
                    }
                    let fr = match fr_res {
                        Ok(frame) => frame,
                        Err(e) => {
                            write_res = Err(e.to_string());
                            break;
                        }
                    };
                    let (num, den) = fr.delay().numer_denom_ms();
                    let delay_cs = normalize_gif_delay_cs(num.checked_div(den).unwrap_or(100));
                    let frame_img = if idx == 0 {
                        first_resized.clone()
                    } else {
                        match apply_resize_mode(
                            &DynamicImage::ImageRgba8(fr.into_buffer()),
                            target_w,
                            target_h,
                            mode,
                            pct,
                            no_upscale,
                        ) {
                            Ok(r) => r,
                            Err(e) => {
                                write_res = Err(e);
                                break;
                            }
                        }
                    };
                    let mut px = frame_img.to_rgba8().into_raw();
                    clamp_gif_frame_alpha(&mut px);
                    let mut gf = gif::Frame::from_rgba_speed(nw_u16, nh_u16, &mut px, 12);
                    gf.delay = delay_cs;
                    gf.dispose = gif::DisposalMethod::Background;
                    if let Err(e) = enc.write_frame(&gf) {
                        write_res = Err(e.to_string());
                        break;
                    }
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

    let img = load_image_oriented(input)?;
    check_cancel(cancel)?;
    let resized = apply_resize_mode(&img, target_w, target_h, mode, pct, no_upscale)?;
    let (nw, nh) = (resized.width(), resized.height());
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
        if !rw.is_finite() || !rh.is_finite() {
            return (ow, oh);
        }
        rw = rw.round().max(1.0);
        rh = rh.round().max(1.0);
        let max_edge = rw.max(rh);
        if max_edge > super::MAX_CANVAS_DIM as f64 {
            let cap = super::MAX_CANVAS_DIM as f64 / max_edge;
            rw = (rw * cap).round().max(1.0);
            rh = (rh * cap).round().max(1.0);
        }
        let px = rw * rh;
        if px > super::MAX_CANVAS_PIXELS as f64 {
            let cap = (super::MAX_CANVAS_PIXELS as f64 / px).sqrt();
            rw = (rw * cap).floor().max(1.0);
            rh = (rh * cap).floor().max(1.0);
        }
        (
            rw.min(super::MAX_CANVAS_DIM as f64) as u32,
            rh.min(super::MAX_CANVAS_DIM as f64) as u32,
        )
    };
    if let Some(p) = pct {
        if !p.is_finite() || p <= 0.0 {
            return (ow, oh);
        }
        let factor = (p / 100.0).clamp(0.01, 16.0) as f64;
        return cap_prop(ow as f64 * factor, oh as f64 * factor);
    }
    match (target_w.filter(|&v| v > 0), target_h.filter(|&v| v > 0)) {
        (Some(w), Some(h)) if keep_aspect => {
            let scale = (w as f64 / ow as f64).min(h as f64 / oh as f64);
            cap_prop(ow as f64 * scale, oh as f64 * scale)
        }
        (Some(w), Some(h)) => (w.min(super::MAX_CANVAS_DIM), h.min(super::MAX_CANVAS_DIM)),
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
            let f_val = dx * dx + dy * dy - 1.0;
            // Convert implicit ellipse distance to ~pixel units for crisp 1.25px AA at any resolution.
            let grad_x = 2.0 * dx / rx;
            let grad_y = 2.0 * dy / ry;
            let grad_len = (grad_x * grad_x + grad_y * grad_y).sqrt().max(1e-5);
            let sd_px = f_val / grad_len;
            if sd_px >= 0.75 {
                *px = Rgba([0, 0, 0, 0]);
            } else if sd_px > -0.75 {
                let cov = ((0.75 - sd_px) / 1.5).clamp(0.0, 1.0);
                let a = (px[3] as f32 * cov).round() as u8;
                if a == 0 {
                    *px = Rgba([0, 0, 0, 0]);
                } else {
                    px[3] = a;
                }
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
            "tif" => "tif".into(),
            "png" | "webp" | "gif" | "bmp" | "tiff" => src_ext.clone(),
            _ => "png".into(),
        },
    };

    if src_ext == "gif" && final_ext == "gif" {
        let dec = super::open_gif_decoder_bounded(input)?;
        let mut iter = dec.into_frames();
        let f1_opt = iter.next();
        let f2_opt = if matches!(f1_opt, Some(Ok(_))) {
            iter.next()
        } else {
            None
        };
        let f1 = match f1_opt {
            Some(Ok(fr)) => Some(fr),
            Some(Err(e)) => return Err(format!("Failed to decode GIF frame: {}", e)),
            None => None,
        };
        let f2 = match f2_opt {
            Some(Ok(fr)) => Some(fr),
            Some(Err(e)) => return Err(format!("Failed to decode GIF frame: {}", e)),
            None => None,
        };
        if let (Some(f1), Some(f2)) = (f1, f2) {
            let repeat = read_gif_repeat(input);
            let out_path =
                image_output_path(out_dir, &source_stem(input), "rotated", "gif");
            fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
            let first_transformed =
                transform_frame(f1.buffer().clone(), norm_deg, flip_h, flip_v);
            let w_u16 = first_transformed.width().clamp(1, u16::MAX as u32) as u16;
            let h_u16 = first_transformed.height().clamp(1, u16::MAX as u32) as u16;
            let tmp_path = out_dir.join(format!(".hustfy-{}.gif.tmp", Uuid::new_v4()));
            let f = File::create(&tmp_path).map_err(|e| e.to_string())?;
            let mut enc = match gif::Encoder::new(f, w_u16, h_u16, &[]) {
                Ok(e) => e,
                Err(e) => {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e.to_string());
                }
            };
            let mut write_res = match repeat {
                Some(rep) => enc.set_repeat(rep).map_err(|e| e.to_string()),
                None => Ok(()),
            };
            if write_res.is_ok() {
                for (idx, fr_res) in [Ok(f1), Ok(f2)].into_iter().chain(iter).enumerate() {
                    let fr = match fr_res {
                        Ok(frame) => frame,
                        Err(e) => {
                            write_res = Err(e.to_string());
                            break;
                        }
                    };
                    let (num, den) = fr.delay().numer_denom_ms();
                    let delay_cs = normalize_gif_delay_cs(num.checked_div(den).unwrap_or(100));
                    let mut px = if idx == 0 {
                        first_transformed.clone().into_raw()
                    } else {
                        transform_frame(fr.into_buffer(), norm_deg, flip_h, flip_v).into_raw()
                    };
                    clamp_gif_frame_alpha(&mut px);
                    let mut gf = gif::Frame::from_rgba_speed(w_u16, h_u16, &mut px, 10);
                    gf.delay = delay_cs;
                    gf.dispose = gif::DisposalMethod::Background;
                    if let Err(e) = enc.write_frame(&gf) {
                        write_res = Err(e.to_string());
                        break;
                    }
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
    // Anti-alias the outer border over a 1px band instead of hard-cutting at [0..w-1].
    let max_x = (w - 1) as f32;
    let max_y = (h - 1) as f32;
    if sx <= -1.0 || sy <= -1.0 || sx >= max_x + 1.0 || sy >= max_y + 1.0 {
        return Rgba([0, 0, 0, 0]);
    }
    let edge_cov_x = if sx < 0.0 {
        (sx + 1.0).clamp(0.0, 1.0)
    } else if sx > max_x {
        (max_x + 1.0 - sx).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let edge_cov_y = if sy < 0.0 {
        (sy + 1.0).clamp(0.0, 1.0)
    } else if sy > max_y {
        (max_y + 1.0 - sy).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let edge_cov = edge_cov_x * edge_cov_y;
    let cx = sx.clamp(0.0, max_x);
    let cy = sy.clamp(0.0, max_y);
    let ix = cx.floor() as i32;
    let iy = cy.floor() as i32;
    let fx = cx - ix as f32;
    let fy = cy - iy as f32;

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
    // Divide by UNCLAMPED acc_a to prevent Catmull-Rom overshoot brightening edge RGB.
    if acc_a <= 1e-4 {
        return Rgba([0, 0, 0, 0]);
    }
    let out_a = (acc_a.clamp(0.0, 1.0) * edge_cov).clamp(0.0, 1.0);
    if out_a <= 1e-4 {
        return Rgba([0, 0, 0, 0]);
    }
    Rgba([
        (acc_rgb[0] / acc_a).round().clamp(0.0, 255.0) as u8,
        (acc_rgb[1] / acc_a).round().clamp(0.0, 255.0) as u8,
        (acc_rgb[2] / acc_a).round().clamp(0.0, 255.0) as u8,
        (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
    ])
}

pub fn apply_straighten_img_bg(
    img: &DynamicImage,
    angle_deg: f32,
    auto_crop: bool,
    bg_color: Option<[u8; 3]>,
) -> DynamicImage {
    let clamped = if angle_deg.is_finite() {
        angle_deg.clamp(-45.0, 45.0)
    } else {
        0.0
    };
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

    let mut inv_scale_x = 1.0f32;
    let mut inv_scale_y = 1.0f32;
    if check_canvas_budget(dst_w, dst_h).is_err() {
        let cap_scale = ((super::MAX_CANVAS_PIXELS as f64 / (dst_w as f64 * dst_h as f64)).sqrt())
            .min(super::MAX_CANVAS_DIM as f64 / dst_w.max(dst_h) as f64)
            .min(1.0);
        let new_w = ((dst_w as f64 * cap_scale).floor().max(1.0)) as u32;
        let new_h = ((dst_h as f64 * cap_scale).floor().max(1.0)) as u32;
        inv_scale_x = dst_w as f32 / new_w.max(1) as f32;
        inv_scale_y = dst_h as f32 / new_h.max(1) as f32;
        dst_w = new_w;
        dst_h = new_h;
    }

    let cx = (w.saturating_sub(1)) as f32 * 0.5;
    let cy = (h.saturating_sub(1)) as f32 * 0.5;
    let dcx = (dst_w.saturating_sub(1)) as f32 * 0.5;
    let dcy = (dst_h.saturating_sub(1)) as f32 * 0.5;
    let max_x = (w.saturating_sub(1)) as f32;
    let max_y = (h.saturating_sub(1)) as f32;

    let mut out = RgbaImage::new(dst_w, dst_h);
    for (x, y, px) in out.enumerate_pixels_mut() {
        let dx = (x as f32 - dcx) * inv_scale_x;
        let dy = (y as f32 - dcy) * inv_scale_y;
        let mut sx = dx * cos_a + dy * sin_a + cx;
        let mut sy = -dx * sin_a + dy * cos_a + cy;
        if auto_crop {
            sx = sx.clamp(0.0, max_x);
            sy = sy.clamp(0.0, max_y);
        }
        let mut s = sample_bicubic(&rgba, sx, sy);
        if !auto_crop {
            if let Some(bg) = bg_color {
                let a = s[3] as f32 / 255.0;
                let inv = 1.0 - a;
                s = Rgba([
                    (s[0] as f32 * a + bg[0] as f32 * inv).round().clamp(0.0, 255.0) as u8,
                    (s[1] as f32 * a + bg[1] as f32 * inv).round().clamp(0.0, 255.0) as u8,
                    (s[2] as f32 * a + bg[2] as f32 * inv).round().clamp(0.0, 255.0) as u8,
                    255,
                ]);
            }
        }
        *px = s;
    }
    DynamicImage::ImageRgba8(out)
}

pub fn apply_straighten_img(img: &DynamicImage, angle_deg: f32, auto_crop: bool) -> DynamicImage {
    apply_straighten_img_bg(img, angle_deg, auto_crop, None)
}

pub fn straighten_image_ex(
    input: &Path,
    out_dir: &Path,
    angle_deg: f32,
    auto_crop: bool,
    bg_color: Option<[u8; 3]>,
    out_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let clamped = if angle_deg.is_finite() {
        angle_deg.clamp(-45.0, 45.0)
    } else {
        0.0
    };
    if clamped.abs() >= 0.05 && !auto_crop {
        let rad = clamped.to_radians();
        let rw = (img.width() as f32 * rad.cos().abs() + img.height() as f32 * rad.sin().abs()).round().max(1.0) as u32;
        let rh = (img.width() as f32 * rad.sin().abs() + img.height() as f32 * rad.cos().abs()).round().max(1.0) as u32;
        check_canvas_budget(rw, rh)?;
    }
    let out = apply_straighten_img_bg(&img, angle_deg, auto_crop, bg_color);
    let out_path = image_output_path(out_dir, &source_stem(input), "straight", out_ext);
    save_image_hq(&out, &out_path, out_ext, 95)?;
    Ok(out_path)
}

pub fn straighten_image(
    input: &Path,
    out_dir: &Path,
    angle_deg: f32,
    auto_crop: bool,
    out_ext: &str,
) -> Result<PathBuf, String> {
    straighten_image_ex(input, out_dir, angle_deg, auto_crop, None, out_ext)
}

pub fn split_image_grid(
    input: &Path,
    out_dir: &Path,
    rows: u32,
    cols: u32,
    tile_ext: &str,
) -> Result<PathBuf, String> {
    let img = load_image_oriented(input)?;
    let iw = img.width().max(1);
    let ih = img.height().max(1);
    let r = rows.clamp(1, 6).min(ih);
    let c = cols.clamp(1, 6).min(iw);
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

fn read_image_dims_fast(path: &Path) -> Result<(u32, u32), String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "svg" | "heic" | "heif" | "avif") {
        let img = load_image_oriented(path)?;
        return Ok((img.width().max(1), img.height().max(1)));
    }
    if let Ok(reader) = image::ImageReader::open(path).and_then(|r| r.with_guessed_format()) {
        let orient = reader
            .into_decoder()
            .ok()
            .and_then(|mut d| d.orientation().ok());
        if let Ok((w, h)) = image::image_dimensions(path) {
            let swap = matches!(
                orient,
                Some(
                    image::metadata::Orientation::Rotate90
                        | image::metadata::Orientation::Rotate270
                        | image::metadata::Orientation::Rotate90FlipH
                        | image::metadata::Orientation::Rotate270FlipH
                )
            );
            return Ok(if swap { (h.max(1), w.max(1)) } else { (w.max(1), h.max(1)) });
        }
    }
    let img = load_image_oriented(path)?;
    Ok((img.width().max(1), img.height().max(1)))
}

#[allow(clippy::too_many_arguments)]
pub fn combine_images_ex(
    inputs: &[PathBuf],
    out_dir: &Path,
    layout: CombineLayout,
    spacing: u32,
    bg: [u8; 4],
    match_size: bool,
    out_ext: &str,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<PathBuf, String> {
    if inputs.is_empty() {
        return Err("Select at least one image to combine".into());
    }
    check_cancel(cancel)?;
    let mut dims = Vec::with_capacity(inputs.len());
    for p in inputs {
        check_cancel(cancel)?;
        dims.push(read_image_dims_fast(p)?);
    }

    let gap = spacing.min(200);
    type CombinePlan = (u32, u32, Vec<(i64, i64, u32, u32)>);
    let (canvas_w, canvas_h, placements): CombinePlan = match layout {
        CombineLayout::Horizontal => {
            let target_h = if match_size {
                dims[0].1.clamp(1, 4096)
            } else {
                dims.iter().map(|d| d.1).max().unwrap_or(1)
            };
            let mut x = 0u64;
            let mut pos = Vec::with_capacity(dims.len());
            for (idx, &(iw, ih)) in dims.iter().enumerate() {
                if idx > 0 {
                    x = x.saturating_add(gap as u64);
                }
                let (dw, dh) = if match_size {
                    let s = target_h as f64 / ih.max(1) as f64;
                    ((iw as f64 * s).round().max(1.0) as u32, target_h)
                } else {
                    (iw, ih)
                };
                let y = (target_h.saturating_sub(dh)) / 2;
                pos.push((x as i64, y as i64, dw, dh));
                x = x.saturating_add(dw as u64);
            }
            if x > super::MAX_CANVAS_DIM as u64 {
                return Err(format!("Combined width {} px exceeds {} px limit.", x, super::MAX_CANVAS_DIM));
            }
            (x.max(1) as u32, target_h.max(1), pos)
        }
        CombineLayout::Vertical => {
            let target_w = if match_size {
                dims[0].0.clamp(1, 4096)
            } else {
                dims.iter().map(|d| d.0).max().unwrap_or(1)
            };
            let mut y = 0u64;
            let mut pos = Vec::with_capacity(dims.len());
            for (idx, &(iw, ih)) in dims.iter().enumerate() {
                if idx > 0 {
                    y = y.saturating_add(gap as u64);
                }
                let (dw, dh) = if match_size {
                    let s = target_w as f64 / iw.max(1) as f64;
                    (target_w, (ih as f64 * s).round().max(1.0) as u32)
                } else {
                    (iw, ih)
                };
                let x = (target_w.saturating_sub(dw)) / 2;
                pos.push((x as i64, y as i64, dw, dh));
                y = y.saturating_add(dh as u64);
            }
            if y > super::MAX_CANVAS_DIM as u64 {
                return Err(format!("Combined height {} px exceeds {} px limit.", y, super::MAX_CANVAS_DIM));
            }
            (target_w.max(1), y.max(1) as u32, pos)
        }
        CombineLayout::Grid(cols_raw) => {
            let cols = (cols_raw.clamp(1, 12) as usize).min(dims.len().max(1));
            let rows = dims.len().div_ceil(cols);
            let cell_w = if match_size {
                dims[0].0.clamp(1, 4096)
            } else {
                dims.iter().map(|d| d.0).max().unwrap_or(1)
            };
            let cell_h = if match_size {
                dims[0].1.clamp(1, 4096)
            } else {
                dims.iter().map(|d| d.1).max().unwrap_or(1)
            };
            let total_w = (cols as u64)
                .saturating_mul(cell_w as u64)
                .saturating_add((cols.saturating_sub(1) as u64).saturating_mul(gap as u64));
            let total_h = (rows as u64)
                .saturating_mul(cell_h as u64)
                .saturating_add((rows.saturating_sub(1) as u64).saturating_mul(gap as u64));
            if total_w > super::MAX_CANVAS_DIM as u64 || total_h > super::MAX_CANVAS_DIM as u64 {
                return Err(format!(
                    "Combined grid {}×{} exceeds {} px dimension limit (enable Match size or use fewer images).",
                    total_w, total_h, super::MAX_CANVAS_DIM
                ));
            }
            let mut pos = Vec::with_capacity(dims.len());
            for (idx, &(iw, ih)) in dims.iter().enumerate() {
                let r = (idx / cols) as u32;
                let c = (idx % cols) as u32;
                let (dw, dh) = if match_size {
                    let s = (cell_w as f64 / iw.max(1) as f64).min(cell_h as f64 / ih.max(1) as f64);
                    (
                        (iw as f64 * s).round().max(1.0) as u32,
                        (ih as f64 * s).round().max(1.0) as u32,
                    )
                } else {
                    (iw, ih)
                };
                let x = c * (cell_w + gap) + cell_w.saturating_sub(dw) / 2;
                let y = r * (cell_h + gap) + cell_h.saturating_sub(dh) / 2;
                pos.push((x as i64, y as i64, dw, dh));
            }
            (total_w.max(1) as u32, total_h.max(1) as u32, pos)
        }
    };

    check_canvas_budget(canvas_w, canvas_h)?;
    let eff_bg = if has_transparency_bg(bg, out_ext) { bg } else { [bg[0], bg[1], bg[2], 255] };
    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, Rgba(eff_bg));
    // Stream one image at a time onto the canvas so peak RAM drops ~60%.
    for (p, (x, y, dw, dh)) in inputs.iter().zip(placements) {
        check_cancel(cancel)?;
        let img = load_image_oriented(p)?;
        let fitted = if img.width() != dw || img.height() != dh {
            resize_premultiplied(&img, dw, dh, FilterType::Lanczos3)
        } else {
            img
        };
        let _ = has_transparency(&fitted);
        imageops::overlay(&mut canvas, &fitted.to_rgba8(), x, y);
    }
    let stem = source_stem(&inputs[0]);
    let out_path = image_output_path(out_dir, &stem, "combined", out_ext);
    save_image_hq(&DynamicImage::ImageRgba8(canvas), &out_path, out_ext, 95)?;
    Ok(out_path)
}

fn has_transparency_bg(bg: [u8; 4], out_ext: &str) -> bool {
    bg[3] < 255 && !matches!(out_ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "bmp")
}

pub fn combine_images(
    inputs: &[PathBuf],
    out_dir: &Path,
    layout: CombineLayout,
    spacing: u32,
    bg: [u8; 4],
    out_ext: &str,
) -> Result<PathBuf, String> {
    combine_images_ex(inputs, out_dir, layout, spacing, bg, false, out_ext, None)
}
