use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Geometry, Path, Stroke};
use iced::widget::image as iced_image;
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

#[derive(Default)]
pub struct InteractiveState {
    dragging: bool,
    drag_start: Option<[f32; 2]>,
    drag_curr: Option<[f32; 2]>,
}

pub struct ImageCanvasProgram<'a> {
    pub handle: iced_image::Handle,
    pub img_w: u32,
    pub img_h: u32,
    pub mode: CanvasMode,
    pub dark: bool,
    pub on_event: Option<fn(CanvasEvent) -> crate::image_ui::ImageMessage>,
    pub _marker: std::marker::PhantomData<&'a ()>,
}

fn fit_rect(bounds: Rectangle, img_w: u32, img_h: u32) -> Rectangle {
    let iw = img_w.max(1) as f32;
    let ih = img_h.max(1) as f32;
    let pad = 8.0f32;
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
        // target_ratio = pixel_w / pixel_h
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
    let w_clamped = w.min(1.0 - x0);
    let h_clamped = h.min(1.0 - y0);
    [x0, y0, w_clamped, h_clamped]
}

impl<'a> canvas::Program<crate::image_ui::ImageMessage> for ImageCanvasProgram<'a> {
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
            CanvasMode::Crop { aspect, .. } => match event {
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
                    let pos = cursor.position_in(bounds)?;
                    let n = to_norm(pos, fitted);
                    state.drag_curr = Some(n);
                    if let Some(start) = state.drag_start {
                        let rect = normalize_box(start, n, *aspect, self.img_w, self.img_h);
                        return Some(canvas::Action::publish(on_event(CanvasEvent::CropChanged(rect))));
                    }
                    Some(canvas::Action::request_redraw())
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                    state.dragging = false;
                    let msg = state.drag_start.zip(state.drag_curr).map(|(s, c)| {
                        on_event(CanvasEvent::CropChanged(normalize_box(
                            s, c, *aspect, self.img_w, self.img_h,
                        )))
                    });
                    state.drag_start = None;
                    state.drag_curr = None;
                    msg.map(canvas::Action::publish)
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
                    let pos = cursor.position_in(bounds)?;
                    state.drag_curr = Some(to_norm(pos, fitted));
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

        // Subtle checkerboard behind image so transparent PNG/cutouts are clearly visible.
        let tile = 10.0f32;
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

        match &self.mode {
            CanvasMode::Preview => {}
            CanvasMode::Crop { rect, circle, .. } => {
                let cx = fitted.x + rect[0] * fitted.width;
                let cy = fitted.y + rect[1] * fitted.height;
                let cw = rect[2] * fitted.width;
                let ch = rect[3] * fitted.height;
                let dim = Color::from_rgba(0.0, 0.0, 0.0, 0.55);
                // Top / bottom / left / right shaded regions outside crop box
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

                let stroke = Stroke::default().with_color(Color::WHITE).with_width(1.6);
                frame.stroke_rectangle(Point::new(cx, cy), Size::new(cw, ch), stroke);
                if *circle {
                    let ring = Path::new(|b| {
                        let rx = cw / 2.0;
                        let ry = ch / 2.0;
                        let ox = cx + rx;
                        let oy = cy + ry;
                        for i in 0..=48 {
                            let t = (i as f32 / 48.0) * std::f32::consts::TAU;
                            let p = Point::new(ox + t.cos() * rx, oy + t.sin() * ry);
                            if i == 0 {
                                b.move_to(p);
                            } else {
                                b.line_to(p);
                            }
                        }
                    });
                    frame.stroke(&ring, Stroke::default().with_color(Color::WHITE).with_width(1.5));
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
                            .with_width(1.5),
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
                            Color::from_rgba(0.94, 0.27, 0.27, 0.22),
                        );
                        frame.stroke_rectangle(
                            Point::new(rx, ry),
                            Size::new(rw, rh),
                            Stroke::default().with_color(Color::WHITE).with_width(1.4),
                        );
                    }
                }
            }
            CanvasMode::SplitGrid { rows, cols } => {
                let r = (*rows).clamp(1, 6);
                let c = (*cols).clamp(1, 6);
                let stroke = Stroke::default()
                    .with_color(Color::from_rgba(1.0, 1.0, 1.0, 0.9))
                    .with_width(1.5);
                let shadow = Stroke::default()
                    .with_color(Color::from_rgba(0.0, 0.0, 0.0, 0.5))
                    .with_width(2.5);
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
                    frame.stroke(
                        &ring,
                        Stroke::default().with_color(Color::BLACK).with_width(3.0),
                    );
                    frame.stroke(
                        &ring,
                        Stroke::default().with_color(Color::WHITE).with_width(1.5),
                    );
                }
            }
            CanvasMode::Compare { other, split } => {
                let split_x = fitted.x + split.clamp(0.0, 1.0) * fitted.width;
                if let Some((other_h, _, _)) = other {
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
                let line = Path::line(
                    Point::new(split_x, fitted.y),
                    Point::new(split_x, fitted.y + fitted.height),
                );
                frame.stroke(
                    &line,
                    Stroke::default().with_color(Color::BLACK).with_width(3.0),
                );
                frame.stroke(
                    &line,
                    Stroke::default().with_color(Color::WHITE).with_width(1.6),
                );
                let knob = Path::circle(Point::new(split_x, fitted.y + fitted.height / 2.0), 8.0);
                frame.fill(&knob, Color::WHITE);
                frame.stroke(&knob, Stroke::default().with_color(Color::BLACK).with_width(1.4));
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
        _state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        let Some(pos) = cursor.position_in(bounds) else {
            return mouse::Interaction::default();
        };
        let fitted = fit_rect(bounds, self.img_w, self.img_h);
        if !fitted.contains(pos) {
            return mouse::Interaction::default();
        }
        match self.mode {
            CanvasMode::Crop { .. } | CanvasMode::Redact { .. } | CanvasMode::ColorPick { .. } => {
                mouse::Interaction::Crosshair
            }
            CanvasMode::Compare { .. } => mouse::Interaction::ResizingHorizontally,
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
    Canvas::new(ImageCanvasProgram {
        handle,
        img_w,
        img_h,
        mode,
        dark,
        on_event,
        _marker: std::marker::PhantomData,
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
