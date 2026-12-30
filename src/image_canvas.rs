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
    SplitGrid {
        rows: u32,
        cols: u32,
    },
    ColorPick {
        point: Option<[f32; 2]>,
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
    PointMoved([f32; 2]),
    CompareSplitChanged(f32),
    PanDelta([f32; 2]),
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
    dragging: bool,
    crop_handle: Option<CropHandle>,
    drag_start: Option<[f32; 2]>,
    drag_curr: Option<[f32; 2]>,
    last_pan_pos: Option<Point>,
    orig_rect: [f32; 4],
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
    let x = (bounds.width - draw_w) * 0.5 + pan[0];
    let y = (bounds.height - draw_h) * 0.5 + pan[1];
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

fn normalize_box(a: [f32; 2], b: [f32; 2], aspect: Option<f32>, img_w: u32, img_h: u32) -> [f32; 4] {
    let min_s = 0.02_f32;
    let Some(target_ratio) = aspect else {
        let x0 = a[0].min(b[0]).clamp(0.0, 1.0);
        let y0 = a[1].min(b[1]).clamp(0.0, 1.0);
        let w = safe_clamp((b[0] - a[0]).abs(), min_s.min(1.0 - x0), 1.0 - x0);
        let h = safe_clamp((b[1] - a[1]).abs(), min_s.min(1.0 - y0), 1.0 - y0);
        return [x0, y0, w, h];
    };

    let drag_left = b[0] < a[0];
    let drag_up = b[1] < a[1];
    let avail_w = if drag_left { a[0] } else { 1.0 - a[0] }.max(0.001);
    let avail_h = if drag_up { a[1] } else { 1.0 - a[1] }.max(0.001);

    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let dx = (b[0] - a[0]).abs();
    let dy_as_w = ((b[1] - a[1]).abs() * ih * target_ratio) / iw;
    let mut w = safe_clamp(dx.max(dy_as_w), min_s.min(avail_w), avail_w);
    let mut h = (w * iw) / (target_ratio * ih);
    if h > avail_h {
        h = avail_h;
        w = safe_clamp((h * ih * target_ratio) / iw, min_s.min(avail_w), avail_w);
    } else if h < min_s.min(avail_h) {
        h = min_s.min(avail_h);
        w = safe_clamp((h * ih * target_ratio) / iw, min_s.min(avail_w), avail_w);
    }
    let x0 = if drag_left { (a[0] - w).max(0.0) } else { a[0].min(1.0 - w) }.max(0.0);
    let y0 = if drag_up { (a[1] - h).max(0.0) } else { a[1].min(1.0 - h) }.max(0.0);
    [x0, y0, w.min(1.0 - x0), h.min(1.0 - y0)]
}

/// Adjusts an existing normalized crop rect to match `aspect` (`pixel_w / pixel_h`), keeping its center.
pub fn snap_crop_to_aspect(rect: [f32; 4], aspect: f32, img_w: u32, img_h: u32) -> [f32; 4] {
    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let cx = (rect[0] + rect[2] * 0.5).clamp(0.0, 1.0);
    let cy = (rect[1] + rect[3] * 0.5).clamp(0.0, 1.0);

    let mut px_w = (rect[2] * iw).max(8.0);
    let mut px_h = (rect[3] * ih).max(8.0);
    let cur_ratio = px_w / px_h.max(1.0);
    if cur_ratio > aspect {
        px_w = px_h * aspect;
    } else {
        px_h = px_w / aspect;
    }
    if px_w > iw {
        let s = iw / px_w;
        px_w *= s;
        px_h *= s;
    }
    if px_h > ih {
        let s = ih / px_h;
        px_w *= s;
        px_h *= s;
    }

    let nw = safe_clamp(px_w / iw, 0.02, 1.0);
    let nh = safe_clamp(px_h / ih, 0.02, 1.0);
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

    match handle {
        CropHandle::NW => {
            l = safe_clamp(curr[0], 0.0, r - min_s);
            t = safe_clamp(curr[1], 0.0, b - min_s);
        }
        CropHandle::NE => {
            r = safe_clamp(curr[0], l + min_s, 1.0);
            t = safe_clamp(curr[1], 0.0, b - min_s);
        }
        CropHandle::SW => {
            l = safe_clamp(curr[0], 0.0, r - min_s);
            b = safe_clamp(curr[1], t + min_s, 1.0);
        }
        CropHandle::SE => {
            r = safe_clamp(curr[0], l + min_s, 1.0);
            b = safe_clamp(curr[1], t + min_s, 1.0);
        }
        CropHandle::N => {
            t = safe_clamp(curr[1], 0.0, b - min_s);
        }
        CropHandle::S => {
            b = safe_clamp(curr[1], t + min_s, 1.0);
        }
        CropHandle::W => {
            l = safe_clamp(curr[0], 0.0, r - min_s);
        }
        CropHandle::E => {
            r = safe_clamp(curr[0], l + min_s, 1.0);
        }
        CropHandle::Move | CropHandle::NewBox => {}
    }

    let mut w = (r - l).max(min_s);
    let mut h = (b - t).max(min_s);

    if let Some(ratio) = aspect {
        let iw = img_w.max(1) as f32;
        let ih = img_h.max(1) as f32;
        match handle {
            CropHandle::N | CropHandle::S => {
                let desired_w = (h * ih * ratio) / iw;
                let mid_x = (l + r) * 0.5;
                let avail_h = if handle == CropHandle::N { b } else { 1.0 - t };
                w = safe_clamp(desired_w, min_s.min(1.0), 1.0);
                h = ((w * iw) / (ratio * ih)).min(avail_h);
                w = safe_clamp((h * ih * ratio) / iw, min_s.min(1.0), 1.0);
                l = safe_clamp(mid_x - w * 0.5, 0.0, 1.0 - w);
                if handle == CropHandle::N {
                    t = (b - h).max(0.0);
                }
            }
            CropHandle::W | CropHandle::E => {
                let desired_h = (w * iw) / (ratio * ih);
                let mid_y = (t + b) * 0.5;
                let avail_w = if handle == CropHandle::W { r } else { 1.0 - l };
                h = safe_clamp(desired_h, min_s.min(1.0), 1.0);
                w = ((h * ih * ratio) / iw).min(avail_w);
                h = safe_clamp((w * iw) / (ratio * ih), min_s.min(1.0), 1.0);
                t = safe_clamp(mid_y - h * 0.5, 0.0, 1.0 - h);
                if handle == CropHandle::W {
                    l = (r - w).max(0.0);
                }
            }
            CropHandle::NW | CropHandle::NE | CropHandle::SW | CropHandle::SE => {
                let avail_w = if matches!(handle, CropHandle::NW | CropHandle::SW) {
                    r
                } else {
                    1.0 - l
                };
                let avail_h = if matches!(handle, CropHandle::NW | CropHandle::NE) {
                    b
                } else {
                    1.0 - t
                };
                let dw_norm = (w - orig[2]).abs() / orig[2].max(min_s);
                let dh_norm = (h - orig[3]).abs() / orig[3].max(min_s);
                if dw_norm >= dh_norm {
                    let desired_h = (w * iw) / (ratio * ih);
                    if desired_h <= avail_h {
                        h = desired_h.max(min_s.min(avail_h));
                    } else {
                        h = avail_h.max(0.001);
                        w = safe_clamp((h * ih * ratio) / iw, min_s.min(avail_w), avail_w);
                    }
                } else {
                    let desired_w = (h * ih * ratio) / iw;
                    if desired_w <= avail_w {
                        w = desired_w.max(min_s.min(avail_w));
                    } else {
                        w = avail_w.max(0.001);
                        h = safe_clamp((w * iw) / (ratio * ih), min_s.min(avail_h), avail_h);
                    }
                }
                if matches!(handle, CropHandle::NW | CropHandle::SW) {
                    l = (r - w).max(0.0);
                }
                if matches!(handle, CropHandle::NW | CropHandle::NE) {
                    t = (b - h).max(0.0);
                }
            }
            CropHandle::Move | CropHandle::NewBox => {}
        }
    }

    let l_c = safe_clamp(l, 0.0, 0.98);
    let t_c = safe_clamp(t, 0.0, 0.98);
    [
        l_c,
        t_c,
        safe_clamp(w, min_s.min(1.0 - l_c), 1.0 - l_c),
        safe_clamp(h, min_s.min(1.0 - t_c), 1.0 - t_c),
    ]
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
                let fitted_b = fit_rect_zoom(bounds, *ow, *oh, self.zoom, self.pan);
                if let Some(op) = self.compare_opacity {
                    frame.draw_image(fitted, &self.handle);
                    frame.draw_image(
                        fitted_b,
                        canvas::Image::new(other_h.clone()).opacity(op.clamp(0.0, 1.0)),
                    );
                } else if let Some(split) = self.compare_split {
                    let sx = fitted.x + split.clamp(0.0, 1.0) * fitted.width;
                    let left_clip = Rectangle {
                        x: 0.0,
                        y: 0.0,
                        width: sx.max(0.0),
                        height: bounds.height,
                    };
                    // Clip Before image to the left half so transparent After regions reveal the checkerboard.
                    if left_clip.width > 0.0 {
                        frame.with_clip(left_clip, |f| {
                            f.draw_image(fitted, &self.handle);
                        });
                    }
                    let right_clip = Rectangle {
                        x: sx,
                        y: 0.0,
                        width: (bounds.width - sx).max(0.0),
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
        // Always release stale drag state if the OS window loses focus mid-drag.
        if matches!(event, Event::Window(window::Event::Unfocused)) {
            if state.dragging {
                state.dragging = false;
                state.crop_handle = None;
                state.drag_start = None;
                state.drag_curr = None;
                state.last_pan_pos = None;
                return Some(canvas::Action::request_redraw());
            }
            return None;
        }

        let fitted = fit_rect_zoom(bounds, self.img_w, self.img_h, self.zoom, self.pan);

        match &self.mode {
            CanvasMode::Preview | CanvasMode::SplitGrid { .. } | CanvasMode::Straighten => {
                // Allow click-drag panning whenever zoomed beyond Fit.
                if self.zoom <= 1.01 {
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
                            if dx.abs() > 0.1 || dy.abs() > 0.1 {
                                return Some(canvas::Action::publish(CanvasEvent::PanDelta([dx, dy])));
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
            CanvasMode::ColorPick { .. } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    if fitted.contains(pos) {
                        let norm = to_norm(pos, fitted);
                        return Some(canvas::Action::publish(CanvasEvent::ColorPicked(norm)));
                    }
                    None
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
                    return None;
                }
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
                        if (c[0] - s[0]).abs() < 0.015 && (c[1] - s[1]).abs() < 0.015 {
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
        }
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
                                .with_color(Color::from_rgb8(0xEF, 0x44, 0x44))
                                .with_width(1.8),
                        );
                    }
                    if state.dragging {
                        if let (Some(s), Some(c)) = (state.drag_start, state.drag_curr) {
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
                CanvasMode::SplitGrid { rows, cols } => {
                    let r = (*rows).clamp(1, 6);
                    let c = (*cols).clamp(1, 6);
                    let stroke = Stroke::default()
                        .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.92))
                        .with_width(1.6);
                    let shadow = Stroke::default()
                        .with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))
                        .with_width(2.8);
                    for i in 1..c {
                        let x = fitted.x + (i as f32 / c as f32) * fitted.width;
                        let p = Path::line(
                            Point::new(x, fitted.y),
                            Point::new(x, fitted.y + fitted.height),
                        );
                        frame.stroke(&p, shadow);
                        frame.stroke(&p, stroke);
                    }
                    for j in 1..r {
                        let y = fitted.y + (j as f32 / r as f32) * fitted.height;
                        let p = Path::line(
                            Point::new(fitted.x, y),
                            Point::new(fitted.x + fitted.width, y),
                        );
                        frame.stroke(&p, shadow);
                        frame.stroke(&p, stroke);
                    }
                }
                CanvasMode::ColorPick { point } => {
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
                        let knob =
                            Path::circle(Point::new(split_x, fitted.y + fitted.height * 0.5), 9.0);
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
        if state.dragging {
            return match state.crop_handle {
                Some(CropHandle::Move) => mouse::Interaction::Grabbing,
                Some(CropHandle::NW | CropHandle::SE) => mouse::Interaction::ResizingDiagonallyDown,
                Some(CropHandle::NE | CropHandle::SW) => mouse::Interaction::ResizingDiagonallyUp,
                Some(CropHandle::N | CropHandle::S) => mouse::Interaction::ResizingVertically,
                Some(CropHandle::W | CropHandle::E) => mouse::Interaction::ResizingHorizontally,
                _ => match self.mode {
                    CanvasMode::Compare { .. } => mouse::Interaction::ResizingHorizontally,
                    CanvasMode::Preview | CanvasMode::SplitGrid { .. } | CanvasMode::Straighten => {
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
            CanvasMode::Preview | CanvasMode::SplitGrid { .. } | CanvasMode::Straighten
                if self.zoom > 1.01 =>
            {
                mouse::Interaction::Grab
            }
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
    use super::{hit_test_crop_handle, normalize_box, snap_crop_to_aspect, CropHandle};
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
}
