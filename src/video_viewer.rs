use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Fill, Geometry, Path, Stroke, Text};
use iced::widget::image as iced_image;
use iced::widget::stack;
use iced::{window, Color, Element, Length, Point, Rectangle, Size, Theme};

#[derive(Debug, Clone)]
pub enum ViewerEvent {
    TogglePlay,
    CropChanged([f32; 4]),
    CropCommit,
    ImageOverlayChanged([f32; 4]),
    TextPosChanged([f32; 2]),
    BlurBoxAdded([f32; 4]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveOverlayTool {
    None,
    Crop,
    Image,
    Text,
    Blur,
}

#[derive(Debug, Clone)]
pub struct ViewerOverlays {
    pub tool: ActiveOverlayTool,
    pub crop_rect: [f32; 4],
    pub crop_aspect: Option<f32>,
    pub image_overlay: Option<(iced_image::Handle, [f32; 4], f32)>, // (handle, rect, opacity)
    pub text_overlay: Option<(String, [f32; 2], f32, [u8; 3])>,     // (text, pos, font_size, rgb)
    pub blur_boxes: Vec<([f32; 4], bool)>,                          // (rect, delogo)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImgDrag {
    Move,
    ResizeSe,
}

#[derive(Default)]
pub struct ViewerState {
    crop_drag: Option<CropHandle>,
    img_drag: Option<ImgDrag>,
    text_dragging: bool,
    drag_start: Point,
    orig_rect: [f32; 4],
    blur_start: Option<Point>,
    blur_cur: Option<Point>,
}

const HANDLE_HIT: f32 = 12.0;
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
    // 12px padding ensures 0..1 edge crop handles are never clipped at monitor borders.
    let pad = 12.0_f32;
    let avail_w = (bounds.width - pad * 2.0).max(1.0);
    let avail_h = (bounds.height - pad * 2.0).max(1.0);
    let iw = img_w as f32;
    let ih = img_h as f32;
    let scale = (avail_w / iw).min(avail_h / ih);
    let w = (iw * scale).max(1.0);
    let h = (ih * scale).max(1.0);
    Rectangle::new(
        Point::new((bounds.width - w) * 0.5, (bounds.height - h) * 0.5),
        Size::new(w, h),
    )
}

fn norm_to_px(r: [f32; 4], img_rect: Rectangle) -> Rectangle {
    Rectangle::new(
        Point::new(
            img_rect.x + r[0] * img_rect.width,
            img_rect.y + r[1] * img_rect.height,
        ),
        Size::new(r[2] * img_rect.width, r[3] * img_rect.height),
    )
}

fn local_cursor(cursor: mouse::Cursor, bounds: Rectangle) -> Option<Point> {
    cursor
        .position()
        .map(|p| Point::new(p.x - bounds.x, p.y - bounds.y))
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
        if ratio.is_finite() && ratio > 0.0 && img_w > 0 && img_h > 0 {
            let img_ratio = img_w as f32 / img_h as f32;
            let norm_ratio = ratio / img_ratio;
            // Drive size from the dragged axis & anchor the opposite edge/corner!
            let (mut w, mut h) = match handle {
                CropHandle::N | CropHandle::S => {
                    let h = (b - t).clamp(MIN_CROP, 1.0);
                    (h * norm_ratio, h)
                }
                _ => {
                    let w = (r - l).clamp(MIN_CROP, 1.0);
                    (w, w / norm_ratio)
                }
            };
            if w > 1.0 {
                w = 1.0;
                h = w / norm_ratio;
            }
            if h > 1.0 {
                h = 1.0;
                w = h * norm_ratio;
            }
            let (x, y) = match handle {
                CropHandle::Nw => ((r - w).clamp(0.0, 1.0 - w), (b - h).clamp(0.0, 1.0 - h)),
                CropHandle::Ne => (l.clamp(0.0, 1.0 - w), (b - h).clamp(0.0, 1.0 - h)),
                CropHandle::Sw => ((r - w).clamp(0.0, 1.0 - w), t.clamp(0.0, 1.0 - h)),
                CropHandle::Se => (l.clamp(0.0, 1.0 - w), t.clamp(0.0, 1.0 - h)),
                CropHandle::N => {
                    let cx = (l + r) * 0.5;
                    ((cx - w * 0.5).clamp(0.0, 1.0 - w), (b - h).clamp(0.0, 1.0 - h))
                }
                CropHandle::S => {
                    let cx = (l + r) * 0.5;
                    ((cx - w * 0.5).clamp(0.0, 1.0 - w), t.clamp(0.0, 1.0 - h))
                }
                CropHandle::W => {
                    let cy = (t + b) * 0.5;
                    ((r - w).clamp(0.0, 1.0 - w), (cy - h * 0.5).clamp(0.0, 1.0 - h))
                }
                CropHandle::E => {
                    let cy = (t + b) * 0.5;
                    (l.clamp(0.0, 1.0 - w), (cy - h * 0.5).clamp(0.0, 1.0 - h))
                }
                CropHandle::Move => (l, t),
            };
            [x, y, w.max(MIN_CROP), h.max(MIN_CROP)]
        } else {
            clamp_rect(rect)
        }
    } else {
        clamp_rect(rect)
    }
}

/* ---------- Layer 0: Solid black monitor + video frame + optional image overlay ---------- */
struct BaseVideoProgram {
    frame: iced_image::Handle,
    img_w: u32,
    img_h: u32,
    image_overlay: Option<(iced_image::Handle, [f32; 4], f32)>,
}

impl canvas::Program<ViewerEvent> for BaseVideoProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let img_rect = fit_rect(bounds, self.img_w, self.img_h);
        let mut base = canvas::Frame::new(renderer, bounds.size());
        base.fill_rectangle(Point::ORIGIN, bounds.size(), Fill::from(Color::BLACK));
        base.draw_image(img_rect, canvas::Image::new(self.frame.clone()));
        if let Some((ref handle, rect, opacity)) = self.image_overlay {
            let ir = norm_to_px(rect, img_rect);
            base.draw_image(
                ir,
                canvas::Image::new(handle.clone()).opacity(opacity.clamp(0.05, 1.0)),
            );
        }
        vec![base.into_geometry()]
    }
}

/* ---------- Layer 1: Vector overlays & mouse interaction (strictly ABOVE video frame) ---------- */
struct OverlayProgram {
    img_w: u32,
    img_h: u32,
    overlays: ViewerOverlays,
}

impl canvas::Program<ViewerEvent> for OverlayProgram {
    type State = ViewerState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<ViewerEvent>> {
        if matches!(event, Event::Window(window::Event::Unfocused)) {
            let had_crop = state.crop_drag.take().is_some();
            if had_crop
                || state.img_drag.take().is_some()
                || state.text_dragging
                || state.blur_start.take().is_some()
            {
                state.text_dragging = false;
                state.blur_cur = None;
                if had_crop {
                    return Some(canvas::Action::publish(ViewerEvent::CropCommit));
                }
                return Some(canvas::Action::request_redraw());
            }
            return None;
        }

        let img_rect = fit_rect(bounds, self.img_w, self.img_h);
        match self.overlays.tool {
            ActiveOverlayTool::None => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    if img_rect.contains(pos) {
                        Some(canvas::Action::publish(ViewerEvent::TogglePlay).and_capture())
                    } else {
                        None
                    }
                }
                _ => None,
            },
            ActiveOverlayTool::Crop => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let pos = cursor.position_in(bounds)?;
                    let handle = hit_crop_handle(pos, norm_to_px(self.overlays.crop_rect, img_rect))?;
                    state.crop_drag = Some(handle);
                    state.drag_start = pos;
                    state.orig_rect = self.overlays.crop_rect;
                    Some(canvas::Action::capture())
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    let handle = state.crop_drag?;
                    let pos = local_cursor(cursor, bounds)?;
                    let dx = (pos.x - state.drag_start.x) / img_rect.width.max(1.0);
                    let dy = (pos.y - state.drag_start.y) / img_rect.height.max(1.0);
                    let next = apply_crop_drag(
                        state.orig_rect,
                        handle,
                        dx,
                        dy,
                        self.overlays.crop_aspect,
                        self.img_w,
                        self.img_h,
                    );
                    Some(canvas::Action::publish(ViewerEvent::CropChanged(next)).and_capture())
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    state
                        .crop_drag
                        .take()
                        .map(|_| canvas::Action::publish(ViewerEvent::CropCommit).and_capture())
                }
                _ => None,
            },
            ActiveOverlayTool::Image => {
                let (_, rect, _) = self.overlays.image_overlay.as_ref()?;
                match event {
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                        let pos = cursor.position_in(bounds)?;
                        let ir = norm_to_px(*rect, img_rect);
                        let se_x = ir.x + ir.width;
                        let se_y = ir.y + ir.height;
                        if (pos.x - se_x).abs() <= HANDLE_HIT && (pos.y - se_y).abs() <= HANDLE_HIT {
                            state.img_drag = Some(ImgDrag::ResizeSe);
                            state.drag_start = pos;
                            state.orig_rect = *rect;
                            return Some(canvas::Action::capture());
                        }
                        if ir.contains(pos) {
                            state.img_drag = Some(ImgDrag::Move);
                            state.drag_start = pos;
                            state.orig_rect = *rect;
                            return Some(canvas::Action::capture());
                        }
                        None
                    }
                    Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                        let kind = state.img_drag?;
                        let pos = local_cursor(cursor, bounds)?;
                        let dx = (pos.x - state.drag_start.x) / img_rect.width.max(1.0);
                        let dy = (pos.y - state.drag_start.y) / img_rect.height.max(1.0);
                        let next = match kind {
                            ImgDrag::Move => clamp_rect([
                                state.orig_rect[0] + dx,
                                state.orig_rect[1] + dy,
                                state.orig_rect[2],
                                state.orig_rect[3],
                            ]),
                            ImgDrag::ResizeSe => {
                                let orig_w = state.orig_rect[2].max(0.01);
                                let orig_h = state.orig_rect[3].max(0.01);
                                let ratio = orig_w / orig_h;
                                let max_w = (1.0 - state.orig_rect[0]).max(0.05);
                                let max_h = (1.0 - state.orig_rect[1]).max(0.05);
                                let mut nw = (state.orig_rect[2] + dx).clamp(0.05, max_w);
                                let mut nh = nw / ratio;
                                if nh > max_h {
                                    nh = max_h;
                                    nw = (nh * ratio).clamp(0.05, max_w);
                                }
                                if nh < 0.05 {
                                    nh = 0.05;
                                    nw = (nh * ratio).clamp(0.05, max_w);
                                }
                                [state.orig_rect[0], state.orig_rect[1], nw, nh]
                            }
                        };
                        Some(
                            canvas::Action::publish(ViewerEvent::ImageOverlayChanged(next))
                                .and_capture(),
                        )
                    }
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                        state.img_drag.take().map(|_| canvas::Action::capture())
                    }
                    _ => None,
                }
            }
            ActiveOverlayTool::Text => match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    let cur = cursor.position_in(bounds)?;
                    if !img_rect.contains(cur) {
                        return None;
                    }
                    state.text_dragging = true;
                    state.drag_start = cur;
                    Some(canvas::Action::capture())
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    if !state.text_dragging {
                        return None;
                    }
                    let cur = local_cursor(cursor, bounds)?;
                    let nx = ((cur.x - img_rect.x) / img_rect.width.max(1.0)).clamp(0.05, 0.95);
                    let ny = ((cur.y - img_rect.y) / img_rect.height.max(1.0)).clamp(0.05, 0.95);
                    Some(
                        canvas::Action::publish(ViewerEvent::TextPosChanged([nx, ny]))
                            .and_capture(),
                    )
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    if state.text_dragging {
                        state.text_dragging = false;
                        Some(canvas::Action::capture())
                    } else {
                        None
                    }
                }
                _ => None,
            },
            ActiveOverlayTool::Blur => match event {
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
                    let pos = local_cursor(cursor, bounds)?;
                    state.blur_cur = Some(Point::new(
                        pos.x.clamp(img_rect.x, img_rect.x + img_rect.width),
                        pos.y.clamp(img_rect.y, img_rect.y + img_rect.height),
                    ));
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
        match self.overlays.tool {
            ActiveOverlayTool::None => mouse::Interaction::default(),
            ActiveOverlayTool::Blur => {
                if cursor.position_in(bounds).is_some_and(|p| img_rect.contains(p)) {
                    mouse::Interaction::Crosshair
                } else {
                    mouse::Interaction::default()
                }
            }
            ActiveOverlayTool::Text => {
                if state.text_dragging {
                    mouse::Interaction::Grabbing
                } else if cursor.position_in(bounds).is_some_and(|p| img_rect.contains(p)) {
                    mouse::Interaction::Grab
                } else {
                    mouse::Interaction::default()
                }
            }
            ActiveOverlayTool::Image => {
                if let Some(d) = state.img_drag {
                    return match d {
                        ImgDrag::Move => mouse::Interaction::Grabbing,
                        ImgDrag::ResizeSe => mouse::Interaction::ResizingDiagonallyDown,
                    };
                }
                if let (Some((_, rect, _)), Some(pos)) =
                    (&self.overlays.image_overlay, cursor.position_in(bounds))
                {
                    let ir = norm_to_px(*rect, img_rect);
                    if (pos.x - (ir.x + ir.width)).abs() <= HANDLE_HIT
                        && (pos.y - (ir.y + ir.height)).abs() <= HANDLE_HIT
                    {
                        return mouse::Interaction::ResizingDiagonallyDown;
                    }
                    if ir.contains(pos) {
                        return mouse::Interaction::Grab;
                    }
                }
                mouse::Interaction::default()
            }
            ActiveOverlayTool::Crop => {
                let handle = state.crop_drag.or_else(|| {
                    let pos = cursor.position_in(bounds)?;
                    hit_crop_handle(pos, norm_to_px(self.overlays.crop_rect, img_rect))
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
        let mut ov = canvas::Frame::new(renderer, bounds.size());

        // Render text overlay & subtle blur indicators on non-Crop tabs for preview parity.
        if self.overlays.tool != ActiveOverlayTool::Crop {
            if let Some((ref txt, pos, font_size, color)) = self.overlays.text_overlay {
                if !txt.trim().is_empty() {
                    let display_sz = (font_size * (img_rect.height / 720.0)).clamp(12.0, 96.0);
                    let tx = img_rect.x + pos[0] * img_rect.width;
                    let ty = img_rect.y + pos[1] * img_rect.height;
                    let fg = Color::from_rgb8(color[0], color[1], color[2]);
                    ov.fill_text(Text {
                        content: txt.clone(),
                        position: Point::new(tx + 1.5, ty + 1.5),
                        color: Color::from_rgba8(0, 0, 0, 0.78),
                        size: display_sz.into(),
                        align_x: iced::alignment::Horizontal::Center.into(),
                        align_y: iced::alignment::Vertical::Center,
                        ..Text::default()
                    });
                    ov.fill_text(Text {
                        content: txt.clone(),
                        position: Point::new(tx, ty),
                        color: fg,
                        size: display_sz.into(),
                        align_x: iced::alignment::Horizontal::Center.into(),
                        align_y: iced::alignment::Vertical::Center,
                        ..Text::default()
                    });
                }
            }
            if self.overlays.tool != ActiveOverlayTool::Blur {
                for (r, is_delogo) in &self.overlays.blur_boxes {
                    let br = norm_to_px(*r, img_rect);
                    let (fill_c, stroke_c) = if *is_delogo {
                        (
                            Color::from_rgba8(0xEF, 0x44, 0x44, 0.14),
                            Color::from_rgba8(0xEF, 0x44, 0x44, 0.45),
                        )
                    } else {
                        (
                            Color::from_rgba8(0xF5, 0x9E, 0x0B, 0.14),
                            Color::from_rgba8(0xF5, 0x9E, 0x0B, 0.45),
                        )
                    };
                    ov.fill_rectangle(br.position(), br.size(), Fill::from(fill_c));
                    ov.stroke(
                        &Path::rectangle(br.position(), br.size()),
                        Stroke::default().with_color(stroke_c).with_width(1.0),
                    );
                }
            }
        }

        // Interactive vector overlays for the active tool
        match self.overlays.tool {
            ActiveOverlayTool::None | ActiveOverlayTool::Text => {}
            ActiveOverlayTool::Crop => {
                let cr = norm_to_px(self.overlays.crop_rect, img_rect);
                let scrim = Color::from_rgba8(0, 0, 0, 0.58);
                let top_h = (cr.y - img_rect.y).max(0.0);
                let bot_y = cr.y + cr.height;
                let bot_h = (img_rect.y + img_rect.height - bot_y).max(0.0);
                let left_w = (cr.x - img_rect.x).max(0.0);
                let right_x = cr.x + cr.width;
                let right_w = (img_rect.x + img_rect.width - right_x).max(0.0);
                if top_h > 0.0 {
                    ov.fill_rectangle(Point::new(img_rect.x, img_rect.y), Size::new(img_rect.width, top_h), scrim);
                }
                if bot_h > 0.0 {
                    ov.fill_rectangle(Point::new(img_rect.x, bot_y), Size::new(img_rect.width, bot_h), scrim);
                }
                if left_w > 0.0 {
                    ov.fill_rectangle(Point::new(img_rect.x, cr.y), Size::new(left_w, cr.height), scrim);
                }
                if right_w > 0.0 {
                    ov.fill_rectangle(Point::new(right_x, cr.y), Size::new(right_w, cr.height), scrim);
                }
                let grid_c = Color::from_rgba8(255, 255, 255, 0.38);
                for f in [1.0_f32 / 3.0, 2.0 / 3.0] {
                    let gx = cr.x + cr.width * f;
                    let gy = cr.y + cr.height * f;
                    ov.stroke(
                        &Path::line(Point::new(gx, cr.y), Point::new(gx, cr.y + cr.height)),
                        Stroke::default().with_color(grid_c).with_width(1.0),
                    );
                    ov.stroke(
                        &Path::line(Point::new(cr.x, gy), Point::new(cr.x + cr.width, gy)),
                        Stroke::default().with_color(grid_c).with_width(1.0),
                    );
                }
                ov.stroke(
                    &Path::rectangle(cr.position(), cr.size()),
                    Stroke::default().with_color(Color::WHITE).with_width(2.0),
                );
                let hs = 9.0_f32;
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
                    ov.fill_rectangle(
                        Point::new(px - hs * 0.5, py - hs * 0.5),
                        Size::new(hs, hs),
                        Color::WHITE,
                    );
                    ov.stroke(
                        &Path::rectangle(
                            Point::new(px - hs * 0.5, py - hs * 0.5),
                            Size::new(hs, hs),
                        ),
                        Stroke::default()
                            .with_color(Color::from_rgba8(0, 0, 0, 0.55))
                            .with_width(1.0),
                    );
                }
            }
            ActiveOverlayTool::Image => {
                if let Some((_, rect, _)) = &self.overlays.image_overlay {
                    let ir = norm_to_px(*rect, img_rect);
                    let cyan = Color::from_rgb8(0x22, 0xD3, 0xEE);
                    ov.stroke(
                        &Path::rectangle(ir.position(), ir.size()),
                        Stroke::default().with_color(cyan).with_width(1.8),
                    );
                    let hs = 10.0_f32;
                    ov.fill_rectangle(
                        Point::new(ir.x + ir.width - hs * 0.5, ir.y + ir.height - hs * 0.5),
                        Size::new(hs, hs),
                        cyan,
                    );
                }
            }
            ActiveOverlayTool::Blur => {
                for (r, is_delogo) in &self.overlays.blur_boxes {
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
                    ov.fill_rectangle(br.position(), br.size(), Fill::from(fill_c));
                    ov.stroke(
                        &Path::rectangle(br.position(), br.size()),
                        Stroke::default().with_color(stroke_c).with_width(1.8),
                    );
                }
                if let (Some(a), Some(b)) = (state.blur_start, state.blur_cur) {
                    let rx = a.x.min(b.x);
                    let ry = a.y.min(b.y);
                    let rw = (a.x - b.x).abs();
                    let rh = (a.y - b.y).abs();
                    ov.fill_rectangle(
                        Point::new(rx, ry),
                        Size::new(rw, rh),
                        Color::from_rgba8(0x60, 0xA5, 0xFA, 0.24),
                    );
                    ov.stroke(
                        &Path::rectangle(Point::new(rx, ry), Size::new(rw, rh)),
                        Stroke::default()
                            .with_color(Color::from_rgb8(0x60, 0xA5, 0xFA))
                            .with_width(1.8),
                    );
                }
            }
        }

        vec![ov.into_geometry()]
    }
}

pub fn program_monitor<'a>(
    frame: iced_image::Handle,
    img_w: u32,
    img_h: u32,
    overlays: ViewerOverlays,
) -> Element<'a, ViewerEvent> {
    let base = Canvas::new(BaseVideoProgram {
        frame,
        img_w,
        img_h,
        image_overlay: if overlays.tool == ActiveOverlayTool::Crop {
            None
        } else {
            overlays.image_overlay.clone()
        },
    })
    .width(Length::Fill)
    .height(Length::Fill);

    let overlay = Canvas::new(OverlayProgram {
        img_w,
        img_h,
        overlays,
    })
    .width(Length::Fill)
    .height(Length::Fill);

    stack![base, overlay]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
