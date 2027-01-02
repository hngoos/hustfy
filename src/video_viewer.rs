use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Fill, Geometry, Path, Stroke};
use iced::widget::image as iced_image;
use iced::{Color, Element, Length, Point, Rectangle, Size, Theme};

#[derive(Debug, Clone)]
pub enum ViewerEvent {
    CropChanged([f32; 4]),
    CropCommit,
    BlurBoxAdded([f32; 4]),
}

#[derive(Debug, Clone)]
pub enum ViewerOverlay {
    None,
    Crop {
        rect: [f32; 4],
        aspect: Option<f32>,
    },
    Blur {
        boxes: Vec<([f32; 4], bool)>, // (rect, delogo)
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CropHandle {
    Move,
    Nw,
    N,
    Ne,
    E,
    Se,
    S,
    Sw,
    W,
}

#[derive(Default)]
pub struct ViewerState {
    crop_drag: Option<CropHandle>,
    drag_start: Point,
    orig_rect: [f32; 4],
    blur_start: Option<Point>,
    blur_cur: Option<Point>,
}

const HANDLE_HIT: f32 = 10.0;
const MIN_CROP: f32 = 0.05;

pub fn snap_crop_to_aspect(rect: [f32; 4], ratio: f32, img_w: u32, img_h: u32) -> [f32; 4] {
    if !ratio.is_finite() || ratio <= 0.0 || img_w == 0 || img_h == 0 {
        return clamp_rect(rect);
    }
    let img_ratio = img_w as f32 / img_h as f32;
    let cx = rect[0] + rect[2] * 0.5;
    let cy = rect[1] + rect[3] * 0.5;
    let norm_ratio = ratio / img_ratio;
    let mut w = rect[2].clamp(MIN_CROP, 1.0);
    let mut h = w / norm_ratio;
    if h > 1.0 {
        h = 1.0;
        w = h * norm_ratio;
    }
    if w > 1.0 {
        w = 1.0;
        h = w / norm_ratio;
    }
    let x = (cx - w * 0.5).clamp(0.0, (1.0 - w).max(0.0));
    let y = (cy - h * 0.5).clamp(0.0, (1.0 - h).max(0.0));
    [x, y, w, h]
}

fn clamp_rect(r: [f32; 4]) -> [f32; 4] {
    let w = r[2].clamp(MIN_CROP, 1.0);
    let h = r[3].clamp(MIN_CROP, 1.0);
    let x = r[0].clamp(0.0, (1.0 - w).max(0.0));
    let y = r[1].clamp(0.0, (1.0 - h).max(0.0));
    [x, y, w, h]
}

fn fit_rect(bounds: Rectangle, img_w: u32, img_h: u32) -> Rectangle {
    if img_w == 0 || img_h == 0 || bounds.width <= 1.0 || bounds.height <= 1.0 {
        return bounds;
    }
    let pad = 6.0_f32;
    let avail_w = (bounds.width - pad * 2.0).max(1.0);
    let avail_h = (bounds.height - pad * 2.0).max(1.0);
    let iw = img_w as f32;
    let ih = img_h as f32;
    let scale = (avail_w / iw).min(avail_h / ih);
    let w = (iw * scale).max(1.0);
    let h = (ih * scale).max(1.0);
    let x = (bounds.width - w) * 0.5;
    let y = (bounds.height - h) * 0.5;
    Rectangle::new(Point::new(x, y), Size::new(w, h))
}

fn norm_to_px(r: [f32; 4], img_rect: Rectangle) -> Rectangle {
    Rectangle::new(
        Point::new(img_rect.x + r[0] * img_rect.width, img_rect.y + r[1] * img_rect.height),
        Size::new(r[2] * img_rect.width, r[3] * img_rect.height),
    )
}

fn hit_crop_handle(pos: Point, cr: Rectangle) -> Option<CropHandle> {
    let l = cr.x;
    let r = cr.x + cr.width;
    let t = cr.y;
    let b = cr.y + cr.height;
    let mx = (l + r) * 0.5;
    let my = (t + b) * 0.5;
    let near = |px: f32, py: f32| (pos.x - px).abs() <= HANDLE_HIT && (pos.y - py).abs() <= HANDLE_HIT;
    if near(l, t) {
        Some(CropHandle::Nw)
    } else if near(r, t) {
        Some(CropHandle::Ne)
    } else if near(r, b) {
        Some(CropHandle::Se)
    } else if near(l, b) {
        Some(CropHandle::Sw)
    } else if near(mx, t) {
        Some(CropHandle::N)
    } else if near(r, my) {
        Some(CropHandle::E)
    } else if near(mx, b) {
        Some(CropHandle::S)
    } else if near(l, my) {
        Some(CropHandle::W)
    } else if cr.contains(pos) {
        Some(CropHandle::Move)
    } else {
        None
    }
}

fn apply_crop_drag(
    orig: [f32; 4],
    handle: CropHandle,
    dx: f32,
    dy: f32,
    aspect: Option<f32>,
    img_w: u32,
    img_h: u32,
) -> [f32; 4] {
    if handle == CropHandle::Move {
        let w = orig[2];
        let h = orig[3];
        let x = (orig[0] + dx).clamp(0.0, (1.0 - w).max(0.0));
        let y = (orig[1] + dy).clamp(0.0, (1.0 - h).max(0.0));
        return [x, y, w, h];
    }

    let mut l = orig[0];
    let mut t = orig[1];
    let mut r = orig[0] + orig[2];
    let mut b = orig[1] + orig[3];

    match handle {
        CropHandle::Nw => {
            l = (l + dx).clamp(0.0, r - MIN_CROP);
            t = (t + dy).clamp(0.0, b - MIN_CROP);
        }
        CropHandle::Ne => {
            r = (r + dx).clamp(l + MIN_CROP, 1.0);
            t = (t + dy).clamp(0.0, b - MIN_CROP);
        }
        CropHandle::Se => {
            r = (r + dx).clamp(l + MIN_CROP, 1.0);
            b = (b + dy).clamp(t + MIN_CROP, 1.0);
        }
        CropHandle::Sw => {
            l = (l + dx).clamp(0.0, r - MIN_CROP);
            b = (b + dy).clamp(t + MIN_CROP, 1.0);
        }
        CropHandle::N => t = (t + dy).clamp(0.0, b - MIN_CROP),
        CropHandle::S => b = (b + dy).clamp(t + MIN_CROP, 1.0),
        CropHandle::W => l = (l + dx).clamp(0.0, r - MIN_CROP),
        CropHandle::E => r = (r + dx).clamp(l + MIN_CROP, 1.0),
        CropHandle::Move => {}
    }

    let rect = [l, t, (r - l).max(MIN_CROP), (b - t).max(MIN_CROP)];
    if let Some(ratio) = aspect {
        snap_crop_to_aspect(rect, ratio, img_w, img_h)
    } else {
        clamp_rect(rect)
    }
}

struct ViewerProgram {
    frame: iced_image::Handle,
    img_w: u32,
    img_h: u32,
    overlay: ViewerOverlay,
}

impl canvas::Program<ViewerEvent> for ViewerProgram {
    type State = ViewerState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<ViewerEvent>> {
        let img_rect = fit_rect(bounds, self.img_w, self.img_h);
        match &self.overlay {
            ViewerOverlay::None => None,
            ViewerOverlay::Crop { rect, aspect } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    let cr = norm_to_px(*rect, img_rect);
                    let handle = hit_crop_handle(pos, cr)?;
                    state.crop_drag = Some(handle);
                    state.drag_start = pos;
                    state.orig_rect = *rect;
                    Some(canvas::Action::capture())
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    let handle = state.crop_drag?;
                    let pos = cursor.position_in(bounds)?;
                    let dx = (pos.x - state.drag_start.x) / img_rect.width.max(1.0);
                    let dy = (pos.y - state.drag_start.y) / img_rect.height.max(1.0);
                    let next = apply_crop_drag(
                        state.orig_rect,
                        handle,
                        dx,
                        dy,
                        *aspect,
                        self.img_w,
                        self.img_h,
                    );
                    Some(canvas::Action::publish(ViewerEvent::CropChanged(next)).and_capture())
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    if state.crop_drag.take().is_some() {
                        Some(canvas::Action::publish(ViewerEvent::CropCommit).and_capture())
                    } else {
                        None
                    }
                }
                _ => None,
            },
            ViewerOverlay::Blur { .. } => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    if !img_rect.contains(pos) {
                        return None;
                    }
                    state.blur_start = Some(pos);
                    state.blur_cur = Some(pos);
                    Some(canvas::Action::capture())
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    state.blur_start?;
                    let pos = cursor.position_in(bounds)?;
                    let clamped = Point::new(
                        pos.x.clamp(img_rect.x, img_rect.x + img_rect.width),
                        pos.y.clamp(img_rect.y, img_rect.y + img_rect.height),
                    );
                    state.blur_cur = Some(clamped);
                    Some(canvas::Action::request_redraw().and_capture())
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    let (Some(a), Some(b)) = (state.blur_start.take(), state.blur_cur.take()) else {
                        return None;
                    };
                    let x0 = ((a.x.min(b.x) - img_rect.x) / img_rect.width.max(1.0)).clamp(0.0, 1.0);
                    let y0 =
                        ((a.y.min(b.y) - img_rect.y) / img_rect.height.max(1.0)).clamp(0.0, 1.0);
                    let x1 = ((a.x.max(b.x) - img_rect.x) / img_rect.width.max(1.0)).clamp(0.0, 1.0);
                    let y1 =
                        ((a.y.max(b.y) - img_rect.y) / img_rect.height.max(1.0)).clamp(0.0, 1.0);
                    let w = x1 - x0;
                    let h = y1 - y0;
                    if w >= 0.02 && h >= 0.02 {
                        Some(
                            canvas::Action::publish(ViewerEvent::BlurBoxAdded([x0, y0, w, h]))
                                .and_capture(),
                        )
                    } else {
                        None
                    }
                }
                _ => None,
            },
        }
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        let img_rect = fit_rect(bounds, self.img_w, self.img_h);
        match &self.overlay {
            ViewerOverlay::None => mouse::Interaction::default(),
            ViewerOverlay::Blur { .. } => {
                if let Some(pos) = cursor.position_in(bounds) {
                    if img_rect.contains(pos) {
                        return mouse::Interaction::Crosshair;
                    }
                }
                mouse::Interaction::default()
            }
            ViewerOverlay::Crop { rect, .. } => {
                let handle = state.crop_drag.or_else(|| {
                    let pos = cursor.position_in(bounds)?;
                    hit_crop_handle(pos, norm_to_px(*rect, img_rect))
                });
                match handle {
                    Some(CropHandle::Move) => {
                        if state.crop_drag.is_some() {
                            mouse::Interaction::Grabbing
                        } else {
                            mouse::Interaction::Grab
                        }
                    }
                    Some(CropHandle::N | CropHandle::S) => mouse::Interaction::ResizingVertically,
                    Some(CropHandle::E | CropHandle::W) => mouse::Interaction::ResizingHorizontally,
                    Some(CropHandle::Nw | CropHandle::Se) => {
                        mouse::Interaction::ResizingDiagonallyDown
                    }
                    Some(CropHandle::Ne | CropHandle::Sw) => {
                        mouse::Interaction::ResizingDiagonallyUp
                    }
                    None => mouse::Interaction::default(),
                }
            }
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
        let img_rect = fit_rect(bounds, self.img_w, self.img_h);

        // Layer 0: pure black Program Monitor background + crisp opaque video frame (NO checkerboard!)
        let mut base = canvas::Frame::new(renderer, bounds.size());
        base.fill_rectangle(Point::ORIGIN, bounds.size(), Fill::from(Color::BLACK));
        base.draw_image(img_rect, canvas::Image::new(self.frame.clone()));

        // Layer 1: interactive overlay drawn in its own Geometry so wgpu always composites it on top.
        let mut overlay = canvas::Frame::new(renderer, bounds.size());
        match &self.overlay {
            ViewerOverlay::None => {}
            ViewerOverlay::Crop { rect, .. } => {
                let cr = norm_to_px(*rect, img_rect);
                let scrim = Color::from_rgba8(0, 0, 0, 0.58);
                // 4 scrim rectangles surrounding crop box
                let top_h = (cr.y - img_rect.y).max(0.0);
                let bot_y = cr.y + cr.height;
                let bot_h = (img_rect.y + img_rect.height - bot_y).max(0.0);
                let left_w = (cr.x - img_rect.x).max(0.0);
                let right_x = cr.x + cr.width;
                let right_w = (img_rect.x + img_rect.width - right_x).max(0.0);

                if top_h > 0.0 {
                    overlay.fill_rectangle(
                        Point::new(img_rect.x, img_rect.y),
                        Size::new(img_rect.width, top_h),
                        scrim,
                    );
                }
                if bot_h > 0.0 {
                    overlay.fill_rectangle(
                        Point::new(img_rect.x, bot_y),
                        Size::new(img_rect.width, bot_h),
                        scrim,
                    );
                }
                if left_w > 0.0 {
                    overlay.fill_rectangle(
                        Point::new(img_rect.x, cr.y),
                        Size::new(left_w, cr.height),
                        scrim,
                    );
                }
                if right_w > 0.0 {
                    overlay.fill_rectangle(
                        Point::new(right_x, cr.y),
                        Size::new(right_w, cr.height),
                        scrim,
                    );
                }

                // Rule of thirds
                let grid_c = Color::from_rgba8(255, 255, 255, 0.35);
                for f in [1.0_f32 / 3.0, 2.0 / 3.0] {
                    let gx = cr.x + cr.width * f;
                    let gy = cr.y + cr.height * f;
                    overlay.stroke(
                        &Path::line(Point::new(gx, cr.y), Point::new(gx, cr.y + cr.height)),
                        Stroke::default().with_color(grid_c).with_width(1.0),
                    );
                    overlay.stroke(
                        &Path::line(Point::new(cr.x, gy), Point::new(cr.x + cr.width, gy)),
                        Stroke::default().with_color(grid_c).with_width(1.0),
                    );
                }

                // Crisp white border & 8 handles
                overlay.stroke(
                    &Path::rectangle(cr.position(), cr.size()),
                    Stroke::default().with_color(Color::WHITE).with_width(1.8),
                );
                let hs = 7.0_f32;
                let pts = [
                    (cr.x, cr.y),
                    (cr.x + cr.width * 0.5, cr.y),
                    (cr.x + cr.width, cr.y),
                    (cr.x + cr.width, cr.y + cr.height * 0.5),
                    (cr.x + cr.width, cr.y + cr.height),
                    (cr.x + cr.width * 0.5, cr.y + cr.height),
                    (cr.x, cr.y + cr.height),
                    (cr.x, cr.y + cr.height * 0.5),
                ];
                for (px, py) in pts {
                    overlay.fill_rectangle(
                        Point::new(px - hs * 0.5, py - hs * 0.5),
                        Size::new(hs, hs),
                        Color::WHITE,
                    );
                }
            }
            ViewerOverlay::Blur { boxes } => {
                for (r, is_delogo) in boxes {
                    let br = norm_to_px(*r, img_rect);
                    let (fill_c, stroke_c) = if *is_delogo {
                        (
                            Color::from_rgba8(0xEF, 0x44, 0x44, 0.25),
                            Color::from_rgb8(0xEF, 0x44, 0x44),
                        )
                    } else {
                        (
                            Color::from_rgba8(0xF5, 0x9E, 0x0B, 0.25),
                            Color::from_rgb8(0xF5, 0x9E, 0x0B),
                        )
                    };
                    overlay.fill_rectangle(br.position(), br.size(), Fill::from(fill_c));
                    overlay.stroke(
                        &Path::rectangle(br.position(), br.size()),
                        Stroke::default().with_color(stroke_c).with_width(1.6),
                    );
                }
                if let (Some(a), Some(b)) = (state.blur_start, state.blur_cur) {
                    let rx = a.x.min(b.x);
                    let ry = a.y.min(b.y);
                    let rw = (a.x - b.x).abs();
                    let rh = (a.y - b.y).abs();
                    overlay.fill_rectangle(
                        Point::new(rx, ry),
                        Size::new(rw, rh),
                        Color::from_rgba8(0x60, 0xA5, 0xFA, 0.22),
                    );
                    overlay.stroke(
                        &Path::rectangle(Point::new(rx, ry), Size::new(rw, rh)),
                        Stroke::default()
                            .with_color(Color::from_rgb8(0x60, 0xA5, 0xFA))
                            .with_width(1.5),
                    );
                }
            }
        }

        vec![base.into_geometry(), overlay.into_geometry()]
    }
}

pub fn program_monitor<'a>(
    frame: iced_image::Handle,
    img_w: u32,
    img_h: u32,
    overlay: ViewerOverlay,
) -> Element<'a, ViewerEvent> {
    Canvas::new(ViewerProgram {
        frame,
        img_w,
        img_h,
        overlay,
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
