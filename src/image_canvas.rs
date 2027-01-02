use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Fill, Geometry, Path, Stroke};
use iced::widget::image as iced_image;
use iced::widget::stack;
use iced::window;
use iced::{Color, Element, Length, Point, Rectangle, Size, Theme};

#[derive(Debug, Clone)]
pub enum CanvasMode {
    Preview,
    Crop {
        rect: [f32; 4], // normalized [x, y, w, h]
        aspect: Option<f32>,
        circle: bool,
    },
    Straighten,
    Redact {
        boxes: Vec<[f32; 4]>,
    },
    ColorPick {
        point: Option<[f32; 2]>,
        hover_point: Option<[f32; 2]>,
        hover_color: Option<[u8; 3]>,
        hover_hex: Option<String>,
    },
    DragPoint {
        point: [f32; 2],
    },
    Compare {
        other: Option<(iced_image::Handle, u32, u32)>,
        split: f32,
        split_active: bool,
        overlay_opacity: Option<f32>,
    },
}

#[derive(Debug, Clone)]
pub enum CanvasEvent {
    CropChanged([f32; 4]),
    RedactBoxAdded([f32; 4]),
    RedactTooSmall,
    ColorPicked([f32; 2]),
    ColorHovered(Option<[f32; 2]>),
    PointMoved([f32; 2]),
    CompareSplitChanged(f32),
    PanSet([f32; 2]),
    WheelZoom(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CropHandle {
    NW,
    NE,
    SW,
    SE,
    N,
    S,
    W,
    E,
    Move,
    NewBox,
}

#[derive(Default)]
pub struct InteractiveState {
    mode_tag: u8,
    dragging: bool,
    panning: bool,
    crop_handle: Option<CropHandle>,
    drag_start: Option<[f32; 2]>,
    drag_curr: Option<[f32; 2]>,
    last_pan_pos: Option<Point>,
    orig_rect: [f32; 4],
}

impl InteractiveState {
    fn reset_drag(&mut self) {
        self.dragging = false;
        self.panning = false;
        self.crop_handle = None;
        self.drag_start = None;
        self.drag_curr = None;
        self.last_pan_pos = None;
    }
}

fn mode_tag(mode: &CanvasMode) -> u8 {
    match mode {
        CanvasMode::Preview => 0,
        CanvasMode::Crop { .. } => 1,
        CanvasMode::Straighten => 2,
        CanvasMode::Redact { .. } => 3,
        CanvasMode::ColorPick { .. } => 4,
        CanvasMode::DragPoint { .. } => 5,
        CanvasMode::Compare {
            split_active: true,
            overlay_opacity: None,
            ..
        } => 6,
        CanvasMode::Compare { .. } => 7,
    }
}

fn max_pan_for(bounds: Rectangle, fitted: Rectangle) -> [f32; 2] {
    let margin = 16.0_f32;
    let mx = ((fitted.width - bounds.width) * 0.5 + margin).max(0.0);
    let my = ((fitted.height - bounds.height) * 0.5 + margin).max(0.0);
    [mx, my]
}

fn fit_rect_zoom(
    bounds: Rectangle,
    img_w: u32,
    img_h: u32,
    zoom: f32,
    pan: [f32; 2],
) -> Rectangle {
    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let pad = 8.0_f32;
    let avail_w = (bounds.width - pad * 2.0).max(1.0);
    let avail_h = (bounds.height - pad * 2.0).max(1.0);
    let base_scale = (avail_w / iw).min(avail_h / ih);
    let z = if zoom.is_finite() { zoom.clamp(0.5, 8.0) } else { 1.0 };
    let draw_w = iw * base_scale * z;
    let draw_h = ih * base_scale * z;
    let margin = 16.0_f32;
    let max_px = ((draw_w - bounds.width) * 0.5 + margin).max(0.0);
    let max_py = ((draw_h - bounds.height) * 0.5 + margin).max(0.0);
    let cx = if pan[0].is_finite() { pan[0].clamp(-max_px, max_px) } else { 0.0 };
    let cy = if pan[1].is_finite() { pan[1].clamp(-max_py, max_py) } else { 0.0 };
    let x = (bounds.width - draw_w) * 0.5 + cx;
    let y = (bounds.height - draw_h) * 0.5 + cy;
    Rectangle {
        x,
        y,
        width: draw_w,
        height: draw_h,
    }
}

fn to_norm(pos: Point, rect: Rectangle) -> [f32; 2] {
    let nx = ((pos.x - rect.x) / rect.width.max(1.0)).clamp(0.0, 1.0);
    let ny = ((pos.y - rect.y) / rect.height.max(1.0)).clamp(0.0, 1.0);
    [nx, ny]
}

fn safe_clamp(v: f32, lo: f32, hi: f32) -> f32 {
    v.clamp(lo, hi.max(lo))
}

/// Exact aspect-locked `(w, h)` in normalized space fitting within `avail_w × avail_h`.
fn fit_aspect_size(
    avail_w: f32,
    avail_h: f32,
    target_w: f32,
    ratio: f32,
    iw: f32,
    ih: f32,
    min_norm: f32,
) -> (f32, f32) {
    let aw = avail_w.max(0.0001);
    let ah = avail_h.max(0.0001);
    let k = iw / (ratio * ih); // h = w * k
    let max_w = aw.min(ah / k);
    let min_w = min_norm.max(min_norm / k).min(max_w);
    let w = safe_clamp(target_w, min_w, max_w);
    let h = w * k;
    (w, h.min(ah))
}

fn normalize_box(a: [f32; 2], b: [f32; 2], aspect: Option<f32>, img_w: u32, img_h: u32) -> [f32; 4] {
    let min_s = 0.02_f32;
    let valid_aspect = aspect.filter(|r| r.is_finite() && *r > 0.0);
    let Some(target_ratio) = valid_aspect else {
        let mut x0 = a[0].min(b[0]).clamp(0.0, 1.0);
        let mut y0 = a[1].min(b[1]).clamp(0.0, 1.0);
        let w = safe_clamp((b[0] - a[0]).abs(), min_s, 1.0);
        let h = safe_clamp((b[1] - a[1]).abs(), min_s, 1.0);
        if x0 + w > 1.0 {
            x0 = (1.0 - w).max(0.0);
        }
        if y0 + h > 1.0 {
            y0 = (1.0 - h).max(0.0);
        }
        return [x0, y0, w.min(1.0 - x0), h.min(1.0 - y0)];
    };

    let drag_left = b[0] < a[0];
    let drag_up = b[1] < a[1];
    let avail_w = if drag_left { a[0] } else { 1.0 - a[0] }.max(0.0001);
    let avail_h = if drag_up { a[1] } else { 1.0 - a[1] }.max(0.0001);

    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let dx = (b[0] - a[0]).abs();
    let dy_as_w = ((b[1] - a[1]).abs() * ih * target_ratio) / iw;
    let (w, h) = fit_aspect_size(avail_w, avail_h, dx.max(dy_as_w), target_ratio, iw, ih, min_s);
    let x0 = if drag_left {
        (a[0] - w).max(0.0)
    } else {
        a[0].min(1.0 - w)
    }
    .max(0.0);
    let y0 = if drag_up {
        (a[1] - h).max(0.0)
    } else {
        a[1].min(1.0 - h)
    }
    .max(0.0);
    [x0, y0, w.min(1.0 - x0), h.min(1.0 - y0)]
}

/// Adjusts an existing normalized crop rect to match `aspect` (`pixel_w / pixel_h`), keeping its center.
pub fn snap_crop_to_aspect(rect: [f32; 4], aspect: f32, img_w: u32, img_h: u32) -> [f32; 4] {
    if !aspect.is_finite() || aspect <= 0.0 || img_w == 0 || img_h == 0 {
        return rect;
    }
    let iw = img_w as f32;
    let ih = img_h as f32;
    let cx = (rect[0] + rect[2] * 0.5).clamp(0.0, 1.0);
    let cy = (rect[1] + rect[3] * 0.5).clamp(0.0, 1.0);

    let k = iw / (aspect * ih);
    let target_w = rect[2].max(8.0 / iw).min((rect[3].max(8.0 / ih)) / k);
    let (nw, nh) = fit_aspect_size(1.0, 1.0, target_w, aspect, iw, ih, 0.02);
    let nx = safe_clamp(cx - nw * 0.5, 0.0, 1.0 - nw);
    let ny = safe_clamp(cy - nh * 0.5, 0.0, 1.0 - nh);
    [nx, ny, nw, nh]
}

fn hit_test_crop_handle(pos: Point, fitted: Rectangle, rect: [f32; 4]) -> CropHandle {
    let cx = fitted.x + rect[0] * fitted.width;
    let cy = fitted.y + rect[1] * fitted.height;
    let cw = rect[2] * fitted.width;
    let ch = rect[3] * fitted.height;
    let x1 = cx + cw;
    let y1 = cy + ch;
    // Scale hit tolerance down on tiny crop boxes so users can still grab inside to Move.
    let tol = (cw.min(ch) * 0.25).clamp(4.0, 12.0);

    let near_l = (pos.x - cx).abs() <= tol;
    let near_r = (pos.x - x1).abs() <= tol;
    let near_t = (pos.y - cy).abs() <= tol;
    let near_b = (pos.y - y1).abs() <= tol;
    let in_x = pos.x >= cx - tol && pos.x <= x1 + tol;
    let in_y = pos.y >= cy - tol && pos.y <= y1 + tol;

    if near_l && near_t {
        CropHandle::NW
    } else if near_r && near_t {
        CropHandle::NE
    } else if near_l && near_b {
        CropHandle::SW
    } else if near_r && near_b {
        CropHandle::SE
    } else if near_t && in_x {
        CropHandle::N
    } else if near_b && in_x {
        CropHandle::S
    } else if near_l && in_y {
        CropHandle::W
    } else if near_r && in_y {
        CropHandle::E
    } else if pos.x >= cx && pos.x <= x1 && pos.y >= cy && pos.y <= y1 {
        CropHandle::Move
    } else {
        CropHandle::NewBox
    }
}

fn apply_crop_drag(
    handle: CropHandle,
    orig: [f32; 4],
    start: [f32; 2],
    curr: [f32; 2],
    aspect: Option<f32>,
    img_w: u32,
    img_h: u32,
) -> [f32; 4] {
    if handle == CropHandle::NewBox {
        return normalize_box(start, curr, aspect, img_w, img_h);
    }
    if handle == CropHandle::Move {
        let dx = curr[0] - start[0];
        let dy = curr[1] - start[1];
        let nx = safe_clamp(orig[0] + dx, 0.0, 1.0 - orig[2]);
        let ny = safe_clamp(orig[1] + dy, 0.0, 1.0 - orig[3]);
        return [nx, ny, orig[2], orig[3]];
    }

    let mut l = orig[0];
    let mut t = orig[1];
    let mut r = orig[0] + orig[2];
    let mut b = orig[1] + orig[3];
    let min_s = 0.03_f32;
    let dx = curr[0] - start[0];
    let dy = curr[1] - start[1];

    match handle {
        CropHandle::NW => {
            l = safe_clamp(orig[0] + dx, 0.0, r - min_s);
            t = safe_clamp(orig[1] + dy, 0.0, b - min_s);
        }
        CropHandle::NE => {
            r = safe_clamp(orig[0] + orig[2] + dx, l + min_s, 1.0);
            t = safe_clamp(orig[1] + dy, 0.0, b - min_s);
        }
        CropHandle::SW => {
            l = safe_clamp(orig[0] + dx, 0.0, r - min_s);
            b = safe_clamp(orig[1] + orig[3] + dy, t + min_s, 1.0);
        }
        CropHandle::SE => {
            r = safe_clamp(orig[0] + orig[2] + dx, l + min_s, 1.0);
            b = safe_clamp(orig[1] + orig[3] + dy, t + min_s, 1.0);
        }
        CropHandle::N => {
            t = safe_clamp(orig[1] + dy, 0.0, b - min_s);
        }
        CropHandle::S => {
            b = safe_clamp(orig[1] + orig[3] + dy, t + min_s, 1.0);
        }
        CropHandle::W => {
            l = safe_clamp(orig[0] + dx, 0.0, r - min_s);
        }
        CropHandle::E => {
            r = safe_clamp(orig[0] + orig[2] + dx, l + min_s, 1.0);
        }
        CropHandle::Move | CropHandle::NewBox => {}
    }

    let mut w = (r - l).max(min_s);
    let mut h = (b - t).max(min_s);

    if let Some(ratio) = aspect.filter(|x| x.is_finite() && *x > 0.0) {
        let iw = img_w.max(1) as f32;
        let ih = img_h.max(1) as f32;
        let k = iw / (ratio * ih);
        match handle {
            CropHandle::N | CropHandle::S => {
                let mid_x = (l + r) * 0.5;
                let avail_h = if handle == CropHandle::N { b } else { 1.0 - t };
                let (nw, nh) = fit_aspect_size(1.0, avail_h, h / k, ratio, iw, ih, min_s);
                w = nw;
                h = nh;
                l = safe_clamp(mid_x - w * 0.5, 0.0, 1.0 - w);
                if handle == CropHandle::N {
                    t = (b - h).max(0.0);
                }
            }
            CropHandle::W | CropHandle::E => {
                let mid_y = (t + b) * 0.5;
                let avail_w = if handle == CropHandle::W { r } else { 1.0 - l };
                let (nw, nh) = fit_aspect_size(avail_w, 1.0, w, ratio, iw, ih, min_s);
                w = nw;
                h = nh;
                t = safe_clamp(mid_y - h * 0.5, 0.0, 1.0 - h);
                if handle == CropHandle::W {
                    l = (r - w).max(0.0);
                }
            }
            CropHandle::NW | CropHandle::NE | CropHandle::SW | CropHandle::SE => {
                let avail_w = if matches!(handle, CropHandle::NW | CropHandle::SW) {
                    r
                } else {
                    1.0 - orig[0]
                };
                let avail_h = if matches!(handle, CropHandle::NW | CropHandle::NE) {
                    b
                } else {
                    1.0 - orig[1]
                };
                let dw_norm = (w - orig[2]).abs() / orig[2].max(min_s);
                let dh_norm = (h - orig[3]).abs() / orig[3].max(min_s);
                let target_w = if dw_norm >= dh_norm { w } else { h / k };
                let (nw, nh) = fit_aspect_size(avail_w, avail_h, target_w, ratio, iw, ih, min_s);
                w = nw;
                h = nh;
                if matches!(handle, CropHandle::NW | CropHandle::SW) {
                    l = (r - w).max(0.0);
                } else {
                    l = orig[0].min(1.0 - w).max(0.0);
                }
                if matches!(handle, CropHandle::NW | CropHandle::NE) {
                    t = (b - h).max(0.0);
                } else {
                    t = orig[1].min(1.0 - h).max(0.0);
                }
            }
            CropHandle::Move | CropHandle::NewBox => {}
        }
        return [
            safe_clamp(l, 0.0, 1.0 - w),
            safe_clamp(t, 0.0, 1.0 - h),
            w.min(1.0),
            h.min(1.0),
        ];
    }

    let w_c = safe_clamp(w, min_s, 1.0);
    let h_c = safe_clamp(h, min_s, 1.0);
    let l_c = safe_clamp(l, 0.0, 1.0 - w_c);
    let t_c = safe_clamp(t, 0.0, 1.0 - h_c);
    [l_c, t_c, w_c, h_c]
}

/* ---------- Layer 0: Base image + batched checkerboard + GPU-clipped compare ---------- */
struct BaseImageProgram {
    handle: iced_image::Handle,
    img_w: u32,
    img_h: u32,
    compare_other: Option<(iced_image::Handle, u32, u32)>,
    compare_split: Option<f32>,
    compare_opacity: Option<f32>,
    zoom: f32,
    pan: [f32; 2],
    dark: bool,
}

impl canvas::Program<CanvasEvent> for BaseImageProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let fitted = fit_rect_zoom(bounds, self.img_w, self.img_h, self.zoom, self.pan);

        // Clip rendering to canvas viewport so zoomed/panned images stay cleanly inside the card.
        frame.with_clip(Rectangle::new(Point::ORIGIN, bounds.size()), |frame| {
            let tile = 10.0_f32;
            let c_a = if self.dark {
                Color::from_rgb8(0x18, 0x18, 0x1B)
            } else {
                Color::from_rgb8(0xF1, 0xF1, 0xF4)
            };
            let c_b = if self.dark {
                Color::from_rgb8(0x22, 0x22, 0x26)
            } else {
                Color::from_rgb8(0xE4, 0xE4, 0xE8)
            };
            let vis = Rectangle {
                x: fitted.x.max(0.0),
                y: fitted.y.max(0.0),
                width: (fitted.x + fitted.width).min(bounds.width) - fitted.x.max(0.0),
                height: (fitted.y + fitted.height).min(bounds.height) - fitted.y.max(0.0),
            };
            if vis.width > 0.0 && vis.height > 0.0 {
                frame.fill_rectangle(vis.position(), vis.size(), c_a);
                let col_start = ((vis.x - fitted.x) / tile).floor().max(0.0) as usize;
                let row_start = ((vis.y - fitted.y) / tile).floor().max(0.0) as usize;
                let col_end = (((vis.x + vis.width) - fitted.x) / tile).ceil().max(0.0) as usize;
                let row_end = (((vis.y + vis.height) - fitted.y) / tile).ceil().max(0.0) as usize;
                // Batch all odd checkerboard squares into a single GPU path fill.
                let checker_path = Path::new(|b| {
                    for r in row_start..row_end {
                        for c in col_start..col_end {
                            if (r + c) % 2 == 0 {
                                continue;
                            }
                            let x = fitted.x + c as f32 * tile;
                            let y = fitted.y + r as f32 * tile;
                            let w = tile.min(fitted.x + fitted.width - x);
                            let h = tile.min(fitted.y + fitted.height - y);
                            if w > 0.0 && h > 0.0 {
                                b.rectangle(Point::new(x, y), Size::new(w, h));
                            }
                        }
                    }
                });
                frame.fill(&checker_path, c_b);
            }

            if let Some((other_h, ow, oh)) = &self.compare_other {
                // Letterbox `fitted_b` strictly inside `fitted` so aspect-ratio changes (90° rotate / Beautify) never spill out of borders/divider.
                let ow_f = (*ow).max(1) as f32;
                let oh_f = (*oh).max(1) as f32;
                let bs = (fitted.width / ow_f).min(fitted.height / oh_f);
                let bw = ow_f * bs;
                let bh = oh_f * bs;
                let fitted_b = Rectangle {
                    x: fitted.x + (fitted.width - bw) * 0.5,
                    y: fitted.y + (fitted.height - bh) * 0.5,
                    width: bw,
                    height: bh,
                };
                if let Some(op) = self.compare_opacity {
                    frame.draw_image(fitted, &self.handle);
                    frame.draw_image(
                        fitted_b,
                        canvas::Image::new(other_h.clone()).opacity(op.clamp(0.0, 1.0)),
                    );
                } else if let Some(split) = self.compare_split {
                    let sx_c = (fitted.x + split.clamp(0.0, 1.0) * fitted.width).clamp(0.0, bounds.width);
                    let left_clip = Rectangle {
                        x: 0.0,
                        y: 0.0,
                        width: sx_c,
                        height: bounds.height,
                    };
                    // Clip Before image to the left half so transparent After regions reveal the checkerboard.
                    if left_clip.width > 0.0 {
                        frame.with_clip(left_clip, |f| {
                            f.draw_image(fitted, &self.handle);
                        });
                    }
                    let right_clip = Rectangle {
                        x: sx_c,
                        y: 0.0,
                        width: (bounds.width - sx_c).max(0.0),
                        height: bounds.height,
                    };
                    if right_clip.width > 0.0 {
                        frame.with_clip(right_clip, |f| {
                            f.draw_image(fitted_b, other_h);
                        });
                    }
                } else {
                    frame.draw_image(fitted, &self.handle);
                }
            } else {
                frame.draw_image(fitted, &self.handle);
            }
        });

        vec![frame.into_geometry()]
    }
}

/* ---------- Layer 1: Vector overlays & mouse interaction (strictly above image) ---------- */
struct OverlayProgram {
    img_w: u32,
    img_h: u32,
    mode: CanvasMode,
    zoom: f32,
    pan: [f32; 2],
    dark: bool,
}

impl canvas::Program<CanvasEvent> for OverlayProgram {
    type State = InteractiveState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<CanvasEvent>> {
        let cur_tag = mode_tag(&self.mode);
        if state.mode_tag != cur_tag {
            state.mode_tag = cur_tag;
            if state.dragging || state.panning {
                state.reset_drag();
            }
        }

        // Always release stale drag state if the OS window loses focus mid-drag.
        if matches!(event, Event::Window(window::Event::Unfocused)) {
            if state.dragging || state.panning {
                state.reset_drag();
                return Some(canvas::Action::request_redraw());
            }
            return None;
        }

        // Mouse-wheel zoom over the canvas.
        if let Event::Mouse(mouse::Event::WheelScrolled { delta }) = event {
            if cursor.position_in(bounds).is_some() {
                let dy = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y,
                    mouse::ScrollDelta::Pixels { y, .. } => *y / 60.0,
                };
                if dy.abs() > 0.01 {
                    return Some(canvas::Action::publish(CanvasEvent::WheelZoom(dy)));
                }
            }
        }

        let fitted = fit_rect_zoom(bounds, self.img_w, self.img_h, self.zoom, self.pan);

        // Middle/right-button drag pans in any mode when zoomed beyond Fit.
        if self.zoom > 1.01 {
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle | mouse::Button::Right)) => {
                    if let Some(pos) = cursor.position_in(bounds) {
                        state.panning = true;
                        state.last_pan_pos = Some(pos);
                        return Some(canvas::Action::capture());
                    }
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) if state.panning => {
                    let pos = cursor.position()?;
                    let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                    if let Some(prev) = state.last_pan_pos {
                        state.last_pan_pos = Some(local);
                        let dx = local.x - prev.x;
                        let dy = local.y - prev.y;
                        let [mx, my] = max_pan_for(bounds, fitted);
                        let next = [
                            (self.pan[0] + dx).clamp(-mx, mx),
                            (self.pan[1] + dy).clamp(-my, my),
                        ];
                        if (next[0] - self.pan[0]).abs() > 0.1 || (next[1] - self.pan[1]).abs() > 0.1 {
                            return Some(canvas::Action::publish(CanvasEvent::PanSet(next)));
                        }
                    }
                    return None;
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Middle | mouse::Button::Right))
                    if state.panning =>
                {
                    state.panning = false;
                    state.last_pan_pos = None;
                    return Some(canvas::Action::capture());
                }
                _ => {}
            }
        } else if state.panning {
            state.panning = false;
            state.last_pan_pos = None;
        }

        let res = match &self.mode {
            CanvasMode::Preview | CanvasMode::Straighten => {
                // Allow click-drag panning whenever zoomed beyond Fit.
                if self.zoom <= 1.01 {
                    if state.dragging {
                        state.reset_drag();
                    }
                    return None;
                }
                match event {
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                        let pos = cursor.position_in(bounds)?;
                        state.dragging = true;
                        state.last_pan_pos = Some(pos);
                        Some(canvas::Action::capture())
                    }
                    Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                        let pos = cursor.position()?;
                        let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                        if let Some(prev) = state.last_pan_pos {
                            state.last_pan_pos = Some(local);
                            let dx = local.x - prev.x;
                            let dy = local.y - prev.y;
                            let [mx, my] = max_pan_for(bounds, fitted);
                            let next = [
                                (self.pan[0] + dx).clamp(-mx, mx),
                                (self.pan[1] + dy).clamp(-my, my),
                            ];
                            if (next[0] - self.pan[0]).abs() > 0.1 || (next[1] - self.pan[1]).abs() > 0.1 {
                                return Some(canvas::Action::publish(CanvasEvent::PanSet(next)));
                            }
                        }
                        None
                    }
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                        state.dragging = false;
                        state.last_pan_pos = None;
                        Some(canvas::Action::capture())
                    }
                    _ => None,
                }
            }
            CanvasMode::ColorPick { hover_point, .. } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    if fitted.contains(pos) {
                        state.dragging = true;
                        let norm = to_norm(pos, fitted);
                        return Some(canvas::Action::publish(CanvasEvent::ColorHovered(Some(norm))));
                    }
                    None
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    if let Some(pos) = cursor.position_in(bounds) {
                        if fitted.contains(pos) {
                            let norm = to_norm(pos, fitted);
                            return Some(canvas::Action::publish(CanvasEvent::ColorHovered(Some(norm))));
                        }
                    }
                    if state.dragging {
                        if let Some(pos) = cursor.position() {
                            let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                            let norm = to_norm(local, fitted);
                            return Some(canvas::Action::publish(CanvasEvent::ColorHovered(Some(norm))));
                        }
                        None
                    } else if hover_point.is_some() {
                        Some(canvas::Action::publish(CanvasEvent::ColorHovered(None)))
                    } else {
                        None
                    }
                }
                Event::Mouse(mouse::Event::CursorLeft) if !state.dragging => {
                    if hover_point.is_some() {
                        Some(canvas::Action::publish(CanvasEvent::ColorHovered(None)))
                    } else {
                        None
                    }
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                    state.dragging = false;
                    let norm_opt = cursor
                        .position()
                        .map(|pos| to_norm(Point::new(pos.x - bounds.x, pos.y - bounds.y), fitted))
                        .or(*hover_point);
                    if let Some(norm) = norm_opt {
                        Some(canvas::Action::publish(CanvasEvent::ColorPicked(norm)))
                    } else {
                        Some(canvas::Action::capture())
                    }
                }
                _ => None,
            },
            CanvasMode::DragPoint { .. } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    if fitted.contains(pos) {
                        state.dragging = true;
                        let n = to_norm(pos, fitted);
                        return Some(canvas::Action::publish(CanvasEvent::PointMoved(n)));
                    }
                    None
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                    let pos = cursor.position()?;
                    let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                    let n = to_norm(local, fitted);
                    Some(canvas::Action::publish(CanvasEvent::PointMoved(n)))
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                    state.dragging = false;
                    Some(canvas::Action::capture())
                }
                _ => None,
            },
            CanvasMode::Compare {
                split,
                split_active,
                overlay_opacity,
                ..
            } => {
                if !*split_active || overlay_opacity.is_some() {
                    if self.zoom <= 1.01 {
                        if state.dragging {
                            state.reset_drag();
                        }
                        return None;
                    }
                    match event {
                        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                            let pos = cursor.position_in(bounds)?;
                            state.dragging = true;
                            state.last_pan_pos = Some(pos);
                            Some(canvas::Action::capture())
                        }
                        Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                            let pos = cursor.position()?;
                            let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                            if let Some(prev) = state.last_pan_pos {
                                state.last_pan_pos = Some(local);
                                let dx = local.x - prev.x;
                                let dy = local.y - prev.y;
                                let [mx, my] = max_pan_for(bounds, fitted);
                                let next = [
                                    (self.pan[0] + dx).clamp(-mx, mx),
                                    (self.pan[1] + dy).clamp(-my, my),
                                ];
                                if (next[0] - self.pan[0]).abs() > 0.1 || (next[1] - self.pan[1]).abs() > 0.1 {
                                    return Some(canvas::Action::publish(CanvasEvent::PanSet(next)));
                                }
                            }
                            None
                        }
                        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                            state.dragging = false;
                            state.last_pan_pos = None;
                            Some(canvas::Action::capture())
                        }
                        _ => None,
                    }
                } else {
                    match event {
                        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                            let pos = cursor.position_in(bounds)?;
                            let split_x = fitted.x + split.clamp(0.0, 1.0) * fitted.width;
                            let near_line = (pos.x - split_x).abs() <= 14.0
                                && pos.y >= fitted.y - 14.0
                                && pos.y <= fitted.y + fitted.height + 14.0;
                            if fitted.contains(pos) || near_line {
                                state.dragging = true;
                                let n = to_norm(pos, fitted);
                                return Some(canvas::Action::publish(CanvasEvent::CompareSplitChanged(n[0])));
                            }
                            None
                        }
                        Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                            let pos = cursor.position()?;
                            let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                            let n = to_norm(local, fitted);
                            Some(canvas::Action::publish(CanvasEvent::CompareSplitChanged(n[0])))
                        }
                        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                            state.dragging = false;
                            Some(canvas::Action::capture())
                        }
                        _ => None,
                    }
                }
            }
            CanvasMode::Crop { rect, aspect, .. } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    let handle = hit_test_crop_handle(pos, fitted, *rect);
                    if handle != CropHandle::NewBox || fitted.contains(pos) {
                        let n = to_norm(pos, fitted);
                        state.dragging = true;
                        state.crop_handle = Some(handle);
                        state.drag_start = Some(n);
                        state.drag_curr = Some(n);
                        state.orig_rect = *rect;
                        return Some(canvas::Action::capture());
                    }
                    None
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                    let pos = cursor.position()?;
                    let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                    let n = to_norm(local, fitted);
                    state.drag_curr = Some(n);
                    if let (Some(h), Some(s)) = (state.crop_handle, state.drag_start) {
                        if h == CropHandle::NewBox
                            && (n[0] - s[0]).abs() < 0.015
                            && (n[1] - s[1]).abs() < 0.015
                        {
                            return Some(canvas::Action::capture());
                        }
                        let next = apply_crop_drag(h, state.orig_rect, s, n, *aspect, self.img_w, self.img_h);
                        return Some(canvas::Action::publish(CanvasEvent::CropChanged(next)));
                    }
                    Some(canvas::Action::request_redraw())
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                    state.dragging = false;
                    let out = state
                        .crop_handle
                        .zip(state.drag_start)
                        .zip(state.drag_curr)
                        .and_then(|((h, s), c)| {
                            if h == CropHandle::NewBox
                                && (c[0] - s[0]).abs() < 0.015
                                && (c[1] - s[1]).abs() < 0.015
                            {
                                return None;
                            }
                            Some(CanvasEvent::CropChanged(apply_crop_drag(
                                h,
                                state.orig_rect,
                                s,
                                c,
                                *aspect,
                                self.img_w,
                                self.img_h,
                            )))
                        });
                    state.crop_handle = None;
                    state.drag_start = None;
                    state.drag_curr = None;
                    out.map(canvas::Action::publish)
                        .or_else(|| Some(canvas::Action::capture()))
                }
                _ => None,
            },
            CanvasMode::Redact { .. } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    if fitted.contains(pos) {
                        let n = to_norm(pos, fitted);
                        state.dragging = true;
                        state.drag_start = Some(n);
                        state.drag_curr = Some(n);
                        return Some(canvas::Action::request_redraw());
                    }
                    None
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                    let pos = cursor.position()?;
                    let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                    state.drag_curr = Some(to_norm(local, fitted));
                    Some(canvas::Action::request_redraw())
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                    state.dragging = false;
                    let out = state.drag_start.zip(state.drag_curr).map(|(s, c)| {
                        let dx = (c[0] - s[0]).abs();
                        let dy = (c[1] - s[1]).abs();
                        if dx < 0.004 || dy < 0.004 {
                            CanvasEvent::RedactTooSmall
                        } else {
                            let b = normalize_box(s, c, None, self.img_w, self.img_h);
                            CanvasEvent::RedactBoxAdded(b)
                        }
                    });
                    state.drag_start = None;
                    state.drag_curr = None;
                    out.map(canvas::Action::publish)
                        .or_else(|| Some(canvas::Action::request_redraw()))
                }
                _ => None,
            },
        };
        if res.is_none()
            && state.dragging
            && matches!(event, Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)))
        {
            state.reset_drag();
        }
        res
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let fitted = fit_rect_zoom(bounds, self.img_w, self.img_h, self.zoom, self.pan);

        frame.with_clip(Rectangle::new(Point::ORIGIN, bounds.size()), |frame| {
            match &self.mode {
                CanvasMode::Preview => {}
                CanvasMode::Straighten => {
                    // Dense leveling grid makes horizon tilt obvious at a glance.
                    let faint = Stroke::default()
                        .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.28))
                        .with_width(1.0);
                    let shadow = Stroke::default()
                        .with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.28))
                        .with_width(1.8);
                    let mid = Stroke::default()
                        .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.55))
                        .with_width(1.3);
                    for i in 1..6 {
                        let y = fitted.y + fitted.height * (i as f32 / 6.0);
                        let p = Path::line(Point::new(fitted.x, y), Point::new(fitted.x + fitted.width, y));
                        frame.stroke(&p, shadow);
                        frame.stroke(&p, if i == 3 { mid } else { faint });
                        let x = fitted.x + fitted.width * (i as f32 / 6.0);
                        let pv = Path::line(Point::new(x, fitted.y), Point::new(x, fitted.y + fitted.height));
                        frame.stroke(&pv, shadow);
                        frame.stroke(&pv, if i == 3 { mid } else { faint });
                    }
                }
                CanvasMode::Crop { rect, circle, .. } => {
                    let cx = fitted.x + rect[0] * fitted.width;
                    let cy = fitted.y + rect[1] * fitted.height;
                    let cw = rect[2] * fitted.width;
                    let ch = rect[3] * fitted.height;
                    let dim = Color::from_rgba(0.0, 0.0, 0.0, 0.58);

                    if *circle {
                        let rx = cw * 0.5;
                        let ry = ch * 0.5;
                        let ox = cx + rx;
                        let oy = cy + ry;
                        let mask = Path::new(|b| {
                            b.rectangle(fitted.position(), fitted.size());
                            for i in 0..=64 {
                                let t = (i as f32 / 64.0) * std::f32::consts::TAU;
                                let p = Point::new(ox + t.cos() * rx, oy + t.sin() * ry);
                                if i == 0 {
                                    b.move_to(p);
                                } else {
                                    b.line_to(p);
                                }
                            }
                            b.close();
                        });
                        frame.fill(
                            &mask,
                            Fill {
                                style: dim.into(),
                                rule: canvas::fill::Rule::EvenOdd,
                            },
                        );
                    } else {
                        frame.fill_rectangle(
                            Point::new(fitted.x, fitted.y),
                            Size::new(fitted.width, (cy - fitted.y).max(0.0)),
                            dim,
                        );
                        frame.fill_rectangle(
                            Point::new(fitted.x, cy + ch),
                            Size::new(
                                fitted.width,
                                (fitted.y + fitted.height - (cy + ch)).max(0.0),
                            ),
                            dim,
                        );
                        frame.fill_rectangle(
                            Point::new(fitted.x, cy),
                            Size::new((cx - fitted.x).max(0.0), ch),
                            dim,
                        );
                        frame.fill_rectangle(
                            Point::new(cx + cw, cy),
                            Size::new(
                                (fitted.x + fitted.width - (cx + cw)).max(0.0),
                                ch,
                            ),
                            dim,
                        );
                    }

                    let guide_stroke = Stroke::default()
                        .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.35))
                        .with_width(1.0);
                    for i in 1..3 {
                        let gx = cx + cw * (i as f32 / 3.0);
                        let gy = cy + ch * (i as f32 / 3.0);
                        frame.stroke(
                            &Path::line(Point::new(gx, cy), Point::new(gx, cy + ch)),
                            guide_stroke,
                        );
                        frame.stroke(
                            &Path::line(Point::new(cx, gy), Point::new(cx + cw, gy)),
                            guide_stroke,
                        );
                    }

                    frame.stroke_rectangle(
                        Point::new(cx, cy),
                        Size::new(cw, ch),
                        Stroke::default()
                            .with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.6))
                            .with_width(3.0),
                    );
                    frame.stroke_rectangle(
                        Point::new(cx, cy),
                        Size::new(cw, ch),
                        Stroke::default().with_color(Color::WHITE).with_width(1.8),
                    );

                    let draw_handle = |frame: &mut canvas::Frame, hx: f32, hy: f32, sz: f32| {
                        let half = sz * 0.5;
                        frame.fill_rectangle(
                            Point::new(hx - half, hy - half),
                            Size::new(sz, sz),
                            Color::WHITE,
                        );
                        frame.stroke_rectangle(
                            Point::new(hx - half, hy - half),
                            Size::new(sz, sz),
                            Stroke::default()
                                .with_color(Color::from_rgb8(0x11, 0x11, 0x11))
                                .with_width(1.2),
                        );
                    };
                    for (hx, hy) in [
                        (cx, cy),
                        (cx + cw, cy),
                        (cx, cy + ch),
                        (cx + cw, cy + ch),
                    ] {
                        draw_handle(frame, hx, hy, 9.0);
                    }
                    for (hx, hy) in [
                        (cx + cw * 0.5, cy),
                        (cx + cw * 0.5, cy + ch),
                        (cx, cy + ch * 0.5),
                        (cx + cw, cy + ch * 0.5),
                    ] {
                        draw_handle(frame, hx, hy, 6.5);
                    }

                    if *circle {
                        let ring = Path::new(|b| {
                            let rx = cw * 0.5;
                            let ry = ch * 0.5;
                            let ox = cx + rx;
                            let oy = cy + ry;
                            for i in 0..=64 {
                                let t = (i as f32 / 64.0) * std::f32::consts::TAU;
                                let p = Point::new(ox + t.cos() * rx, oy + t.sin() * ry);
                                if i == 0 {
                                    b.move_to(p);
                                } else {
                                    b.line_to(p);
                                }
                            }
                            b.close();
                        });
                        frame.stroke(
                            &ring,
                            Stroke::default()
                                .with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.5))
                                .with_width(3.0),
                        );
                        frame.stroke(
                            &ring,
                            Stroke::default().with_color(Color::WHITE).with_width(1.6),
                        );
                    }
                }
                CanvasMode::Redact { boxes } => {
                    for b in boxes {
                        let rx = fitted.x + b[0] * fitted.width;
                        let ry = fitted.y + b[1] * fitted.height;
                        let rw = b[2] * fitted.width;
                        let rh = b[3] * fitted.height;
                        frame.stroke_rectangle(
                            Point::new(rx, ry),
                            Size::new(rw, rh),
                            Stroke::default()
                                .with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.65))
                                .with_width(3.4),
                        );
                        frame.stroke_rectangle(
                            Point::new(rx, ry),
                            Size::new(rw, rh),
                            Stroke::default()
                                .with_color(Color::from_rgb8(0xEF, 0x44, 0x44))
                                .with_width(1.8),
                        );
                    }
                    if state.dragging {
                        if let (Some(s), Some(c)) = (state.drag_start, state.drag_curr) {
                            if (c[0] - s[0]).abs() >= 0.004 && (c[1] - s[1]).abs() >= 0.004 {
                                let b = normalize_box(s, c, None, self.img_w, self.img_h);
                                let rx = fitted.x + b[0] * fitted.width;
                                let ry = fitted.y + b[1] * fitted.height;
                                let rw = b[2] * fitted.width;
                                let rh = b[3] * fitted.height;
                                frame.fill_rectangle(
                                    Point::new(rx, ry),
                                    Size::new(rw, rh),
                                    Color::from_rgba(0.94, 0.27, 0.27, 0.24),
                                );
                                frame.stroke_rectangle(
                                    Point::new(rx, ry),
                                    Size::new(rw, rh),
                                    Stroke::default().with_color(Color::WHITE).with_width(1.5),
                                );
                            }
                        }
                    }
                }
                CanvasMode::ColorPick {
                    point,
                    hover_point,
                    hover_color,
                    hover_hex,
                } => {
                    if let Some([nx, ny]) = point {
                        let px = fitted.x + nx * fitted.width;
                        let py = fitted.y + ny * fitted.height;
                        let ring = Path::circle(Point::new(px, py), 8.0);
                        frame.stroke(
                            &ring,
                            Stroke::default().with_color(Color::BLACK).with_width(3.0),
                        );
                        frame.stroke(
                            &ring,
                            Stroke::default().with_color(Color::WHITE).with_width(1.6),
                        );
                        let dot = Path::circle(Point::new(px, py), 1.8);
                        frame.fill(&dot, Color::WHITE);
                    }
                    if let (Some([hx, hy]), Some([r, g, b])) = (hover_point, hover_color) {
                        let px = fitted.x + hx * fitted.width;
                        let py = fitted.y + hy * fitted.height;
                        // Precision crosshair at cursor pixel
                        let ch_h = Path::line(Point::new(px - 6.0, py), Point::new(px + 6.0, py));
                        let ch_v = Path::line(Point::new(px, py - 6.0), Point::new(px, py + 6.0));
                        let ch_bg = Stroke::default().with_color(Color::BLACK).with_width(2.6);
                        let ch_fg = Stroke::default().with_color(Color::WHITE).with_width(1.2);
                        frame.stroke(&ch_h, ch_bg);
                        frame.stroke(&ch_v, ch_bg);
                        frame.stroke(&ch_h, ch_fg);
                        frame.stroke(&ch_v, ch_fg);

                        // Floating eyedropper loupe + HEX pill (auto-flips near canvas edges)
                        let pill_w = 88.0_f32;
                        let pill_h = 30.0_f32;
                        let off_x = if px + 16.0 + pill_w > bounds.width {
                            -(16.0 + pill_w)
                        } else {
                            16.0
                        };
                        let off_y = if py - 14.0 - pill_h < 0.0 {
                            16.0
                        } else {
                            -(14.0 + pill_h)
                        };
                        let bx = (px + off_x).clamp(4.0, (bounds.width - pill_w - 4.0).max(4.0));
                        let by = (py + off_y).clamp(4.0, (bounds.height - pill_h - 4.0).max(4.0));
                        frame.fill_rectangle(
                            Point::new(bx, by),
                            Size::new(pill_w, pill_h),
                            Color::from_rgba(0.06, 0.06, 0.08, 0.92),
                        );
                        frame.stroke_rectangle(
                            Point::new(bx, by),
                            Size::new(pill_w, pill_h),
                            Stroke::default()
                                .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.28))
                                .with_width(1.0),
                        );
                        let sw = Path::circle(Point::new(bx + 15.0, by + pill_h * 0.5), 9.0);
                        frame.fill(&sw, Color::from_rgb8(*r, *g, *b));
                        frame.stroke(
                            &sw,
                            Stroke::default().with_color(Color::WHITE).with_width(1.4),
                        );
                        let hex_txt = hover_hex
                            .clone()
                            .unwrap_or_else(|| format!("#{:02X}{:02X}{:02X}", r, g, b));
                        frame.fill_text(canvas::Text {
                            content: hex_txt,
                            position: Point::new(bx + 29.0, by + pill_h * 0.5),
                            color: Color::WHITE,
                            size: 11.0.into(),
                            align_y: iced::alignment::Vertical::Center,
                            ..canvas::Text::default()
                        });
                    }
                }
                CanvasMode::DragPoint { point, .. } => {
                    let px = fitted.x + point[0].clamp(0.0, 1.0) * fitted.width;
                    let py = fitted.y + point[1].clamp(0.0, 1.0) * fitted.height;
                    let h = Path::line(Point::new(px - 10.0, py), Point::new(px + 10.0, py));
                    let v = Path::line(Point::new(px, py - 10.0), Point::new(px, py + 10.0));
                    let dark_s = Stroke::default()
                        .with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.65))
                        .with_width(3.0);
                    let light_s = Stroke::default().with_color(Color::WHITE).with_width(1.5);
                    frame.stroke(&h, dark_s);
                    frame.stroke(&v, dark_s);
                    frame.stroke(&h, light_s);
                    frame.stroke(&v, light_s);
                    let dot = Path::circle(Point::new(px, py), 5.0);
                    frame.fill(&dot, Color::WHITE);
                    frame.stroke(
                        &dot,
                        Stroke::default().with_color(Color::BLACK).with_width(1.4),
                    );
                }
                CanvasMode::Compare {
                    split,
                    split_active,
                    overlay_opacity,
                    ..
                } => {
                    if *split_active && overlay_opacity.is_none() {
                        let split_x = fitted.x + split.clamp(0.0, 1.0) * fitted.width;
                        let line = Path::line(
                            Point::new(split_x, fitted.y),
                            Point::new(split_x, fitted.y + fitted.height),
                        );
                        frame.stroke(
                            &line,
                            Stroke::default().with_color(Color::BLACK).with_width(3.2),
                        );
                        frame.stroke(
                            &line,
                            Stroke::default().with_color(Color::WHITE).with_width(1.6),
                        );
                        let knob_y = (fitted.y + fitted.height * 0.5)
                            .clamp(18.0, (bounds.height - 18.0).max(18.0));
                        let knob = Path::circle(Point::new(split_x, knob_y), 9.0);
                        frame.fill(&knob, Color::WHITE);
                        frame.stroke(
                            &knob,
                            Stroke::default().with_color(Color::BLACK).with_width(1.5),
                        );
                    }
                }
            }

            frame.stroke_rectangle(
                fitted.position(),
                fitted.size(),
                Stroke::default()
                    .with_color(if self.dark {
                        Color::from_rgb8(0x2E, 0x2E, 0x33)
                    } else {
                        Color::from_rgb8(0xD4, 0xD4, 0xD8)
                    })
                    .with_width(1.0),
            );
        });

        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.panning {
            return mouse::Interaction::Grabbing;
        }
        if state.dragging {
            return match state.crop_handle {
                Some(CropHandle::Move) => mouse::Interaction::Grabbing,
                Some(CropHandle::NW | CropHandle::SE) => mouse::Interaction::ResizingDiagonallyDown,
                Some(CropHandle::NE | CropHandle::SW) => mouse::Interaction::ResizingDiagonallyUp,
                Some(CropHandle::N | CropHandle::S) => mouse::Interaction::ResizingVertically,
                Some(CropHandle::W | CropHandle::E) => mouse::Interaction::ResizingHorizontally,
                _ => match self.mode {
                    CanvasMode::Compare {
                        split_active: true,
                        overlay_opacity: None,
                        ..
                    } => mouse::Interaction::ResizingHorizontally,
                    CanvasMode::Preview | CanvasMode::Straighten | CanvasMode::DragPoint { .. } | CanvasMode::Compare { .. } => {
                        mouse::Interaction::Grabbing
                    }
                    _ => mouse::Interaction::Crosshair,
                },
            };
        }
        let Some(pos) = cursor.position_in(bounds) else {
            return mouse::Interaction::default();
        };
        let fitted = fit_rect_zoom(bounds, self.img_w, self.img_h, self.zoom, self.pan);
        match &self.mode {
            CanvasMode::Crop { rect, .. } => match hit_test_crop_handle(pos, fitted, *rect) {
                CropHandle::NW | CropHandle::SE => mouse::Interaction::ResizingDiagonallyDown,
                CropHandle::NE | CropHandle::SW => mouse::Interaction::ResizingDiagonallyUp,
                CropHandle::N | CropHandle::S => mouse::Interaction::ResizingVertically,
                CropHandle::W | CropHandle::E => mouse::Interaction::ResizingHorizontally,
                CropHandle::Move => mouse::Interaction::Grab,
                CropHandle::NewBox if fitted.contains(pos) => mouse::Interaction::Crosshair,
                CropHandle::NewBox => mouse::Interaction::default(),
            },
            CanvasMode::Redact { .. } | CanvasMode::ColorPick { .. } if fitted.contains(pos) => {
                mouse::Interaction::Crosshair
            }
            CanvasMode::DragPoint { .. } if fitted.contains(pos) => mouse::Interaction::Grab,
            CanvasMode::Preview | CanvasMode::Straighten if self.zoom > 1.01 => {
                mouse::Interaction::Grab
            }
            CanvasMode::Compare {
                split_active: false,
                ..
            }
            | CanvasMode::Compare {
                overlay_opacity: Some(_),
                ..
            } if self.zoom > 1.01 => mouse::Interaction::Grab,
            CanvasMode::Compare {
                split,
                split_active: true,
                overlay_opacity: None,
                ..
            } => {
                let split_x = fitted.x + split.clamp(0.0, 1.0) * fitted.width;
                let near_line = (pos.x - split_x).abs() <= 14.0
                    && pos.y >= fitted.y - 14.0
                    && pos.y <= fitted.y + fitted.height + 14.0;
                if fitted.contains(pos) || near_line {
                    mouse::Interaction::ResizingHorizontally
                } else {
                    mouse::Interaction::default()
                }
            }
            _ => mouse::Interaction::default(),
        }
    }
}

pub fn interactive_canvas_ex<'a>(
    handle: iced_image::Handle,
    img_w: u32,
    img_h: u32,
    mode: CanvasMode,
    zoom: f32,
    pan: [f32; 2],
    dark: bool,
) -> Element<'a, CanvasEvent> {
    let (compare_other, compare_split, compare_opacity) = match &mode {
        CanvasMode::Compare {
            other,
            split,
            split_active,
            overlay_opacity,
        } => (
            other.clone(),
            (*split_active && overlay_opacity.is_none()).then_some(*split),
            *overlay_opacity,
        ),
        _ => (None, None, None),
    };
    let base = Canvas::new(BaseImageProgram {
        handle,
        img_w,
        img_h,
        compare_other,
        compare_split,
        compare_opacity,
        zoom,
        pan,
        dark,
    })
    .width(Length::Fill)
    .height(Length::Fill);

    let overlay = Canvas::new(OverlayProgram {
        img_w,
        img_h,
        mode,
        zoom,
        pan,
        dark,
    })
    .width(Length::Fill)
    .height(Length::Fill);

    stack![base, overlay]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::{
        apply_crop_drag, hit_test_crop_handle, normalize_box, snap_crop_to_aspect, CropHandle,
    };
    use iced::{Point, Rectangle};

    #[test]
    fn normalizes_aspect_locked_vertical_drag() {
        let r = normalize_box([0.1, 0.1], [0.1, 0.6], Some(1.0), 1000, 1000);
        assert!(r[2] >= 0.49 && r[3] >= 0.49, "got {:?}", r);
    }

    #[test]
    fn snaps_crop_rect_to_aspect_within_bounds() {
        let r = snap_crop_to_aspect([0.1, 0.1, 0.8, 0.8], 1.0, 2000, 1000);
        let px_w = r[2] * 2000.0;
        let px_h = r[3] * 1000.0;
        assert!((px_w / px_h - 1.0).abs() < 0.01, "ratio={}", px_w / px_h);
        assert!(r[0] >= 0.0 && r[1] >= 0.0 && r[0] + r[2] <= 1.0001 && r[1] + r[3] <= 1.0001);

        let r16 = snap_crop_to_aspect([0.0, 0.0, 1.0, 1.0], 16.0 / 9.0, 1000, 1000);
        let ratio16 = (r16[2] * 1000.0) / (r16[3] * 1000.0);
        assert!((ratio16 - 16.0 / 9.0).abs() < 0.02, "ratio16={}", ratio16);
    }

    #[test]
    fn tiny_crop_box_allows_move_inside_center() {
        let fitted = Rectangle { x: 0.0, y: 0.0, width: 400.0, height: 400.0 };
        let tiny = [0.2, 0.2, 0.05, 0.05]; // 20x20 px box
        let center = Point::new(0.225 * 400.0, 0.225 * 400.0);
        assert_eq!(hit_test_crop_handle(center, fitted, tiny), CropHandle::Move);
    }

    #[test]
    fn v200_aspect_crop_stays_exact_and_guards_nan_and_zero_width() {
        // 1) 1000x2000 portrait with 16:9 corner drag keeps 16:9 ratio.
        let r = apply_crop_drag(
            CropHandle::SE,
            [0.2, 0.2, 0.5, 0.140625],
            [0.7, 0.340625],
            [0.25, 0.34],
            Some(16.0 / 9.0),
            1000,
            2000,
        );
        let ratio = (r[2] * 1000.0) / (r[3] * 2000.0);
        assert!((ratio - 16.0 / 9.0).abs() < 0.02, "corner ratio={ratio} r={r:?}");

        // 2) 3000x1000 landscape with 9:16 edge drag keeps 9:16 ratio.
        let e = apply_crop_drag(
            CropHandle::S,
            [0.4, 0.9, 0.05, 0.08],
            [0.425, 0.98],
            [0.425, 1.0],
            Some(9.0 / 16.0),
            3000,
            1000,
        );
        let eratio = (e[2] * 3000.0) / (e[3] * 1000.0);
        assert!((eratio - 9.0 / 16.0).abs() < 0.02, "edge ratio={eratio} e={e:?}");

        // 3) 1:1 circle NewBox near bottom edge stays 1:1.
        let c = normalize_box([0.5, 0.995], [0.8, 1.0], Some(1.0), 1000, 1000);
        assert!((c[2] - c[3]).abs() < 0.001, "circle rect={c:?}");

        // 4) 1920x1080 small rect snapped to 9:16 keeps 9:16.
        let s = snap_crop_to_aspect([0.4, 0.4, 0.03, 0.03], 9.0 / 16.0, 1920, 1080);
        let sratio = (s[2] * 1920.0) / (s[3] * 1080.0);
        assert!((sratio - 9.0 / 16.0).abs() < 0.02, "snap ratio={sratio} s={s:?}");

        // 5) NaN aspect returns input unchanged without panic.
        let orig = [0.1, 0.1, 0.5, 0.5];
        assert_eq!(snap_crop_to_aspect(orig, f32::NAN, 1000, 1000), orig);

        // 6) Right-edge free box keeps non-zero width.
        let free = normalize_box([1.0, 0.2], [1.0, 0.5], None, 1000, 1000);
        assert!(free[2] >= 0.019 && free[0] + free[2] <= 1.0001, "free={free:?}");
    }
}
