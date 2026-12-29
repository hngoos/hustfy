use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Geometry, Path, Stroke};
use iced::widget::image as iced_image;
use iced::widget::stack;
use iced::{Color, Element, Length, Point, Rectangle, Size, Theme};

#[derive(Debug, Clone)]
pub enum CanvasMode {
    Preview,
    Crop {
        rect: [f32; 4], // normalized [x, y, w, h]
        aspect: Option<f32>,
        circle: bool,
    },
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
    Compare {
        other: Option<(iced_image::Handle, u32, u32)>,
        split: f32,
    },
}

#[derive(Debug, Clone)]
pub enum CanvasEvent {
    CropChanged([f32; 4]),
    RedactBoxAdded([f32; 4]),
    ColorPicked([f32; 2]),
    CompareSplitChanged(f32),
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
    orig_rect: [f32; 4],
}

fn fit_rect(bounds: Rectangle, img_w: u32, img_h: u32) -> Rectangle {
    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let pad = 8.0_f32;
    let avail_w = (bounds.width - pad * 2.0).max(1.0);
    let avail_h = (bounds.height - pad * 2.0).max(1.0);
    let scale = (avail_w / iw).min(avail_h / ih);
    let draw_w = iw * scale;
    let draw_h = ih * scale;
    let x = (bounds.width - draw_w) / 2.0;
    let y = (bounds.height - draw_h) / 2.0;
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

fn normalize_box(a: [f32; 2], b: [f32; 2], aspect: Option<f32>, img_w: u32, img_h: u32) -> [f32; 4] {
    let x0 = a[0].min(b[0]);
    let y0 = a[1].min(b[1]);
    let mut w = (b[0] - a[0]).abs().max(0.02);
    let mut h = (b[1] - a[1]).abs().max(0.02);

    if let Some(target_ratio) = aspect {
        let iw = img_w.max(1) as f32;
        let ih = img_h.max(1) as f32;
        let desired_norm_h = (w * iw) / (target_ratio * ih);
        if y0 + desired_norm_h <= 1.0 {
            h = desired_norm_h.max(0.02);
        } else {
            h = (1.0 - y0).max(0.02);
            w = ((h * ih * target_ratio) / iw).clamp(0.02, 1.0 - x0);
        }
    }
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

    let nw = (px_w / iw).clamp(0.02, 1.0);
    let nh = (px_h / ih).clamp(0.02, 1.0);
    let nx = (cx - nw * 0.5).clamp(0.0, 1.0 - nw);
    let ny = (cy - nh * 0.5).clamp(0.0, 1.0 - nh);
    [nx, ny, nw, nh]
}

fn hit_test_crop_handle(pos: Point, fitted: Rectangle, rect: [f32; 4]) -> CropHandle {
    let cx = fitted.x + rect[0] * fitted.width;
    let cy = fitted.y + rect[1] * fitted.height;
    let cw = rect[2] * fitted.width;
    let ch = rect[3] * fitted.height;
    let x1 = cx + cw;
    let y1 = cy + ch;
    let tol = 12.0_f32;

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
        let nx = (orig[0] + dx).clamp(0.0, 1.0 - orig[2]);
        let ny = (orig[1] + dy).clamp(0.0, 1.0 - orig[3]);
        return [nx, ny, orig[2], orig[3]];
    }

    let mut l = orig[0];
    let mut t = orig[1];
    let mut r = orig[0] + orig[2];
    let mut b = orig[1] + orig[3];
    let min_s = 0.03_f32;

    match handle {
        CropHandle::NW => {
            l = curr[0].clamp(0.0, r - min_s);
            t = curr[1].clamp(0.0, b - min_s);
        }
        CropHandle::NE => {
            r = curr[0].clamp(l + min_s, 1.0);
            t = curr[1].clamp(0.0, b - min_s);
        }
        CropHandle::SW => {
            l = curr[0].clamp(0.0, r - min_s);
            b = curr[1].clamp(t + min_s, 1.0);
        }
        CropHandle::SE => {
            r = curr[0].clamp(l + min_s, 1.0);
            b = curr[1].clamp(t + min_s, 1.0);
        }
        CropHandle::N => {
            t = curr[1].clamp(0.0, b - min_s);
        }
        CropHandle::S => {
            b = curr[1].clamp(t + min_s, 1.0);
        }
        CropHandle::W => {
            l = curr[0].clamp(0.0, r - min_s);
        }
        CropHandle::E => {
            r = curr[0].clamp(l + min_s, 1.0);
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
                let max_w = (mid_x.min(1.0 - mid_x) * 2.0).max(min_s);
                w = desired_w.min(max_w).max(min_s);
                l = (mid_x - w * 0.5).clamp(0.0, 1.0 - w);
                h = ((w * iw) / (ratio * ih)).min(if handle == CropHandle::N { b } else { 1.0 - t });
                if handle == CropHandle::N {
                    t = (b - h).max(0.0);
                }
            }
            CropHandle::W | CropHandle::E => {
                let desired_h = (w * iw) / (ratio * ih);
                let mid_y = (t + b) * 0.5;
                let max_h = (mid_y.min(1.0 - mid_y) * 2.0).max(min_s);
                h = desired_h.min(max_h).max(min_s);
                t = (mid_y - h * 0.5).clamp(0.0, 1.0 - h);
                w = ((h * ih * ratio) / iw).min(if handle == CropHandle::W { r } else { 1.0 - l });
                if handle == CropHandle::W {
                    l = (r - w).max(0.0);
                }
            }
            CropHandle::NW | CropHandle::NE | CropHandle::SW | CropHandle::SE => {
                let desired_h = (w * iw) / (ratio * ih);
                let avail_h = if matches!(handle, CropHandle::NW | CropHandle::NE) {
                    b
                } else {
                    1.0 - t
                };
                if desired_h <= avail_h {
                    h = desired_h.max(min_s);
                } else {
                    h = avail_h.max(min_s);
                    w = ((h * ih * ratio) / iw).max(min_s);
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

    [l.clamp(0.0, 0.98), t.clamp(0.0, 0.98), w.clamp(min_s, 1.0 - l), h.clamp(min_s, 1.0 - t)]
}

/* ---------- Layer 0: Base image + alpha checkerboard (no overlays) ---------- */
struct BaseImageProgram {
    handle: iced_image::Handle,
    img_w: u32,
    img_h: u32,
    compare_other: Option<(iced_image::Handle, u32, u32)>,
    compare_split: f32,
    dark: bool,
}

impl canvas::Program<crate::image_ui::ImageMessage> for BaseImageProgram {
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
        let fitted = fit_rect(bounds, self.img_w, self.img_h);

        // Checkerboard backing so transparent PNG cutouts read clearly.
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
        frame.fill_rectangle(fitted.position(), fitted.size(), c_a);
        let cols = (fitted.width / tile).ceil() as usize;
        let rows = (fitted.height / tile).ceil() as usize;
        for r in 0..rows {
            for c in 0..cols {
                if (r + c) % 2 == 0 {
                    continue;
                }
                let x = fitted.x + c as f32 * tile;
                let y = fitted.y + r as f32 * tile;
                let w = tile.min(fitted.x + fitted.width - x);
                let h = tile.min(fitted.y + fitted.height - y);
                if w > 0.0 && h > 0.0 {
                    frame.fill_rectangle(Point::new(x, y), Size::new(w, h), c_b);
                }
            }
        }

        frame.draw_image(fitted, &self.handle);

        if let Some((other_h, _, _)) = &self.compare_other {
            let split_x = fitted.x + self.compare_split.clamp(0.0, 1.0) * fitted.width;
            let right_w = (fitted.x + fitted.width - split_x).max(0.0);
            if right_w > 1.0 {
                let right_clip = Rectangle {
                    x: split_x,
                    y: fitted.y,
                    width: right_w,
                    height: fitted.height,
                };
                frame.with_clip(right_clip, |f| {
                    f.draw_image(fitted, other_h);
                });
            }
        }

        vec![frame.into_geometry()]
    }
}

/* ---------- Layer 1: Vector overlays & mouse interaction (strictly above image) ---------- */
struct OverlayProgram {
    img_w: u32,
    img_h: u32,
    mode: CanvasMode,
    dark: bool,
    on_event: Option<fn(CanvasEvent) -> crate::image_ui::ImageMessage>,
}

impl canvas::Program<crate::image_ui::ImageMessage> for OverlayProgram {
    type State = InteractiveState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<crate::image_ui::ImageMessage>> {
        let on_event = self.on_event?;
        let fitted = fit_rect(bounds, self.img_w, self.img_h);

        match &self.mode {
            CanvasMode::Preview | CanvasMode::SplitGrid { .. } => None,
            CanvasMode::ColorPick { .. } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    if fitted.contains(pos) {
                        let norm = to_norm(pos, fitted);
                        return Some(canvas::Action::publish(on_event(CanvasEvent::ColorPicked(norm))));
                    }
                    None
                }
                _ => None,
            },
            CanvasMode::Compare { .. } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    if fitted.contains(pos) {
                        state.dragging = true;
                        let n = to_norm(pos, fitted);
                        return Some(canvas::Action::publish(on_event(
                            CanvasEvent::CompareSplitChanged(n[0]),
                        )));
                    }
                    None
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                    let pos = cursor.position_in(bounds)?;
                    let n = to_norm(pos, fitted);
                    Some(canvas::Action::publish(on_event(
                        CanvasEvent::CompareSplitChanged(n[0]),
                    )))
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                    state.dragging = false;
                    Some(canvas::Action::capture())
                }
                _ => None,
            },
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
                    let pos = cursor.position().unwrap_or(Point::ORIGIN);
                    let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                    let n = to_norm(local, fitted);
                    state.drag_curr = Some(n);
                    if let (Some(h), Some(s)) = (state.crop_handle, state.drag_start) {
                        let next = apply_crop_drag(h, state.orig_rect, s, n, *aspect, self.img_w, self.img_h);
                        return Some(canvas::Action::publish(on_event(CanvasEvent::CropChanged(next))));
                    }
                    Some(canvas::Action::request_redraw())
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                    state.dragging = false;
                    let out = state
                        .crop_handle
                        .zip(state.drag_start)
                        .zip(state.drag_curr)
                        .map(|((h, s), c)| {
                            on_event(CanvasEvent::CropChanged(apply_crop_drag(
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
                    let pos = cursor.position().unwrap_or(Point::ORIGIN);
                    let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                    state.drag_curr = Some(to_norm(local, fitted));
                    Some(canvas::Action::request_redraw())
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                    state.dragging = false;
                    let out = state.drag_start.zip(state.drag_curr).and_then(|(s, c)| {
                        let b = normalize_box(s, c, None, self.img_w, self.img_h);
                        (b[2] >= 0.015 && b[3] >= 0.015)
                            .then(|| on_event(CanvasEvent::RedactBoxAdded(b)))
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
        let fitted = fit_rect(bounds, self.img_w, self.img_h);

        match &self.mode {
            CanvasMode::Preview => {}
            CanvasMode::Crop { rect, circle, .. } => {
                let cx = fitted.x + rect[0] * fitted.width;
                let cy = fitted.y + rect[1] * fitted.height;
                let cw = rect[2] * fitted.width;
                let ch = rect[3] * fitted.height;
                let dim = Color::from_rgba(0.0, 0.0, 0.0, 0.58);

                frame.fill_rectangle(
                    Point::new(fitted.x, fitted.y),
                    Size::new(fitted.width, (cy - fitted.y).max(0.0)),
                    dim,
                );
                frame.fill_rectangle(
                    Point::new(fitted.x, cy + ch),
                    Size::new(fitted.width, (fitted.y + fitted.height - (cy + ch)).max(0.0)),
                    dim,
                );
                frame.fill_rectangle(
                    Point::new(fitted.x, cy),
                    Size::new((cx - fitted.x).max(0.0), ch),
                    dim,
                );
                frame.fill_rectangle(
                    Point::new(cx + cw, cy),
                    Size::new((fitted.x + fitted.width - (cx + cw)).max(0.0), ch),
                    dim,
                );

                // Subtle rule-of-thirds guides inside crop box.
                let guide_stroke = Stroke::default()
                    .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.35))
                    .with_width(1.0);
                for i in 1..3 {
                    let gx = cx + cw * (i as f32 / 3.0);
                    let gy = cy + ch * (i as f32 / 3.0);
                    frame.stroke(&Path::line(Point::new(gx, cy), Point::new(gx, cy + ch)), guide_stroke);
                    frame.stroke(&Path::line(Point::new(cx, gy), Point::new(cx + cw, gy)), guide_stroke);
                }

                // Crisp border with dark halo for visibility on bright or dark photos.
                frame.stroke_rectangle(
                    Point::new(cx, cy),
                    Size::new(cw, ch),
                    Stroke::default().with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.6)).with_width(3.0),
                );
                frame.stroke_rectangle(
                    Point::new(cx, cy),
                    Size::new(cw, ch),
                    Stroke::default().with_color(Color::WHITE).with_width(1.8),
                );

                // Corner + mid-edge grab handles.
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
                        Stroke::default().with_color(Color::from_rgb8(0x11, 0x11, 0x11)).with_width(1.2),
                    );
                };
                for (hx, hy) in [
                    (cx, cy),
                    (cx + cw, cy),
                    (cx, cy + ch),
                    (cx + cw, cy + ch),
                ] {
                    draw_handle(&mut frame, hx, hy, 9.0);
                }
                for (hx, hy) in [
                    (cx + cw * 0.5, cy),
                    (cx + cw * 0.5, cy + ch),
                    (cx, cy + ch * 0.5),
                    (cx + cw, cy + ch * 0.5),
                ] {
                    draw_handle(&mut frame, hx, hy, 6.5);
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
                    });
                    frame.stroke(&ring, Stroke::default().with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.5)).with_width(3.0));
                    frame.stroke(&ring, Stroke::default().with_color(Color::WHITE).with_width(1.6));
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
                    let p = Path::line(Point::new(x, fitted.y), Point::new(x, fitted.y + fitted.height));
                    frame.stroke(&p, shadow);
                    frame.stroke(&p, stroke);
                }
                for j in 1..r {
                    let y = fitted.y + (j as f32 / r as f32) * fitted.height;
                    let p = Path::line(Point::new(fitted.x, y), Point::new(fitted.x + fitted.width, y));
                    frame.stroke(&p, shadow);
                    frame.stroke(&p, stroke);
                }
            }
            CanvasMode::ColorPick { point } => {
                if let Some([nx, ny]) = point {
                    let px = fitted.x + nx * fitted.width;
                    let py = fitted.y + ny * fitted.height;
                    let ring = Path::circle(Point::new(px, py), 8.0);
                    frame.stroke(&ring, Stroke::default().with_color(Color::BLACK).with_width(3.0));
                    frame.stroke(&ring, Stroke::default().with_color(Color::WHITE).with_width(1.6));
                }
            }
            CanvasMode::Compare { split, .. } => {
                let split_x = fitted.x + split.clamp(0.0, 1.0) * fitted.width;
                let line = Path::line(
                    Point::new(split_x, fitted.y),
                    Point::new(split_x, fitted.y + fitted.height),
                );
                frame.stroke(&line, Stroke::default().with_color(Color::BLACK).with_width(3.2));
                frame.stroke(&line, Stroke::default().with_color(Color::WHITE).with_width(1.6));
                let knob = Path::circle(Point::new(split_x, fitted.y + fitted.height * 0.5), 9.0);
                frame.fill(&knob, Color::WHITE);
                frame.stroke(&knob, Stroke::default().with_color(Color::BLACK).with_width(1.5));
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
                    _ => mouse::Interaction::Crosshair,
                },
            };
        }
        let Some(pos) = cursor.position_in(bounds) else {
            return mouse::Interaction::default();
        };
        let fitted = fit_rect(bounds, self.img_w, self.img_h);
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
            CanvasMode::Compare { .. } if fitted.contains(pos) => {
                mouse::Interaction::ResizingHorizontally
            }
            _ => mouse::Interaction::default(),
        }
    }
}

pub fn interactive_canvas<'a>(
    handle: iced_image::Handle,
    img_w: u32,
    img_h: u32,
    mode: CanvasMode,
    dark: bool,
    on_event: Option<fn(CanvasEvent) -> crate::image_ui::ImageMessage>,
) -> Element<'a, crate::image_ui::ImageMessage> {
    let (compare_other, compare_split) = match &mode {
        CanvasMode::Compare { other, split } => (other.clone(), *split),
        _ => (None, 0.5),
    };
    let base = Canvas::new(BaseImageProgram {
        handle,
        img_w,
        img_h,
        compare_other,
        compare_split,
        dark,
    })
    .width(Length::Fill)
    .height(Length::Fill);

    let overlay = Canvas::new(OverlayProgram {
        img_w,
        img_h,
        mode,
        dark,
        on_event,
    })
    .width(Length::Fill)
    .height(Length::Fill);

    // Separate stack layers ensure vector overlays ALWAYS render strictly above raster images in wgpu.
    stack![base, overlay]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::snap_crop_to_aspect;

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
}
