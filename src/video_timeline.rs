use crate::theme;
use hustfy_lib::video_tools::{format_timecode, TrimMode};
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Fill, Geometry, Path, Stroke, Text};
use iced::widget::image as iced_image;
use iced::widget::stack;
use iced::{window, Color, Element, Length, Point, Rectangle, Size, Theme};

const PAD_X: f32 = 18.0;
const PILL_TOP_H: f32 = 24.0;
const STRIP_Y: f32 = PILL_TOP_H + 6.0;
const STRIP_H: f32 = 52.0;
const HANDLE_W: f32 = 10.0;
const HANDLE_HIT: f32 = 12.0;
const TOTAL_H: f32 = STRIP_Y + STRIP_H + 22.0;

#[derive(Debug, Clone)]
pub enum TimelineEvent {
    Seek(f64),
    TrimInChanged(f64),
    TrimOutChanged(f64),
    TrimCommit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Playhead,
    TrimIn,
    TrimOut,
}

#[derive(Default)]
pub struct TimelineState {
    drag: Option<DragKind>,
}

fn track_span(bounds_w: f32) -> (f32, f32) {
    let w = (bounds_w - PAD_X * 2.0).max(1.0);
    (PAD_X, w)
}

pub fn time_to_x(t: f64, total_dur: f64, track_x: f32, track_w: f32) -> f32 {
    if total_dur <= 0.0 || !t.is_finite() || track_w <= 1.0 {
        return track_x;
    }
    track_x + ((t.clamp(0.0, total_dur) / total_dur) as f32) * track_w
}

pub fn x_to_time(x: f32, total_dur: f64, track_x: f32, track_w: f32) -> f64 {
    if total_dur <= 0.0 || !x.is_finite() || track_w <= 1.0 {
        return 0.0;
    }
    (((x - track_x) / track_w).clamp(0.0, 1.0) as f64) * total_dur
}

fn intersect_rect(a: Rectangle, b: Rectangle) -> Rectangle {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    Rectangle::new(
        Point::new(x0, y0),
        Size::new((x1 - x0).max(0.0), (y1 - y0).max(0.0)),
    )
}

/* ---------- Layer 0: Filmstrip background & thumbnails ONLY ---------- */
struct BaseStripProgram<'a> {
    filmstrip: &'a [(iced_image::Handle, u32, u32)],
    dark: bool,
}

impl<'a> canvas::Program<TimelineEvent> for BaseStripProgram<'a> {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let (tx, tw) = track_span(bounds.width);
        let strip_rect = Rectangle::new(Point::new(tx, STRIP_Y), Size::new(tw, STRIP_H));
        let mut base = canvas::Frame::new(renderer, bounds.size());
        let bg = if self.dark {
            Color::from_rgb8(0x16, 0x16, 0x1A)
        } else {
            Color::from_rgb8(0xE4, 0xE4, 0xE8)
        };
        base.fill_rectangle(strip_rect.position(), strip_rect.size(), Fill::from(bg));

        if !self.filmstrip.is_empty() {
            let count = ((tw / 52.0).ceil() as usize).clamp(4, 36);
            let tile_w = tw / count as f32;
            for k in 0..count {
                let ti = ((k as f32 + 0.5) / count as f32 * self.filmstrip.len() as f32) as usize;
                let ti = ti.min(self.filmstrip.len() - 1);
                let (ref handle, _, _) = self.filmstrip[ti];
                let tile_r = intersect_rect(
                    Rectangle::new(
                        Point::new(tx + k as f32 * tile_w, STRIP_Y),
                        Size::new(tile_w + 0.5, STRIP_H),
                    ),
                    strip_rect,
                );
                if tile_r.width > 0.5 {
                    base.draw_image(tile_r, canvas::Image::new(handle.clone()));
                }
            }
        }
        vec![base.into_geometry()]
    }
}

/* ---------- Layer 1: Dimmed regions, cyan/red trim handles, white playhead & labels (strictly ABOVE filmstrip) ---------- */
struct OverlayStripProgram {
    duration: f64,
    trim_in: f64,
    trim_out: f64,
    trim_mode: TrimMode,
    playhead: f64,
    p: theme::Palette,
    dark: bool,
}

impl canvas::Program<TimelineEvent> for OverlayStripProgram {
    type State = TimelineState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<TimelineEvent>> {
        if matches!(event, Event::Window(window::Event::Unfocused)) {
            if let Some(kind) = state.drag.take() {
                if matches!(kind, DragKind::TrimIn | DragKind::TrimOut) {
                    return Some(canvas::Action::publish(TimelineEvent::TrimCommit));
                }
                return Some(canvas::Action::request_redraw());
            }
            return None;
        }

        let (tx, tw) = track_span(bounds.width);
        let dur = self.duration.max(0.1);

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let pos = cursor.position_in(bounds)?;
                let x_in = time_to_x(self.trim_in, dur, tx, tw);
                let x_out = time_to_x(self.trim_out, dur, tx, tw);

                let in_strip_y = pos.y >= STRIP_Y - 8.0 && pos.y <= STRIP_Y + STRIP_H + 8.0;
                if in_strip_y {
                    let d_in = (pos.x - x_in).abs();
                    let d_out = (pos.x - x_out).abs();
                    let hit_in = d_in <= HANDLE_HIT;
                    let hit_out = d_out <= HANDLE_HIT;
                    if hit_in && hit_out {
                        // Pick closer handle; when overlapping near 0.0 or right edge, allow pulling free!
                        let pick_out = if (d_out - d_in).abs() <= 2.0 {
                            if self.trim_out >= dur - 0.05 {
                                false
                            } else if self.trim_in <= 0.05 {
                                true
                            } else {
                                pos.x >= x_in
                            }
                        } else {
                            d_out < d_in
                        };
                        state.drag = Some(if pick_out { DragKind::TrimOut } else { DragKind::TrimIn });
                        return Some(canvas::Action::capture());
                    } else if hit_in {
                        state.drag = Some(DragKind::TrimIn);
                        return Some(canvas::Action::capture());
                    } else if hit_out {
                        state.drag = Some(DragKind::TrimOut);
                        return Some(canvas::Action::capture());
                    }
                }
                state.drag = Some(DragKind::Playhead);
                let t = x_to_time(pos.x, dur, tx, tw);
                Some(canvas::Action::publish(TimelineEvent::Seek(t)).and_capture())
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let kind = state.drag?;
                let abs_pos = cursor.position()?;
                let local_x = abs_pos.x - bounds.x;
                let t = x_to_time(local_x, dur, tx, tw);
                match kind {
                    DragKind::Playhead => {
                        Some(canvas::Action::publish(TimelineEvent::Seek(t)).and_capture())
                    }
                    DragKind::TrimIn => {
                        let clamped = t.clamp(0.0, (self.trim_out - 0.1).max(0.0));
                        Some(
                            canvas::Action::publish(TimelineEvent::TrimInChanged(clamped))
                                .and_capture(),
                        )
                    }
                    DragKind::TrimOut => {
                        let clamped = t.clamp((self.trim_in + 0.1).min(dur), dur);
                        Some(
                            canvas::Action::publish(TimelineEvent::TrimOutChanged(clamped))
                                .and_capture(),
                        )
                    }
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if let Some(kind) = state.drag.take() {
                    if matches!(kind, DragKind::TrimIn | DragKind::TrimOut) {
                        return Some(
                            canvas::Action::publish(TimelineEvent::TrimCommit).and_capture(),
                        );
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if let Some(d) = state.drag {
            return match d {
                DragKind::Playhead => mouse::Interaction::Grabbing,
                DragKind::TrimIn | DragKind::TrimOut => mouse::Interaction::ResizingHorizontally,
            };
        }
        let Some(pos) = cursor.position_in(bounds) else {
            return mouse::Interaction::default();
        };
        let (tx, tw) = track_span(bounds.width);
        let dur = self.duration.max(0.1);
        let x_in = time_to_x(self.trim_in, dur, tx, tw);
        let x_out = time_to_x(self.trim_out, dur, tx, tw);
        if pos.y >= STRIP_Y - 8.0 && pos.y <= STRIP_Y + STRIP_H + 8.0 {
            if (pos.x - x_in).abs() <= HANDLE_HIT || (pos.x - x_out).abs() <= HANDLE_HIT {
                return mouse::Interaction::ResizingHorizontally;
            }
            return mouse::Interaction::Grab;
        }
        // Hovering over the floating playhead pill above the strip
        let px = time_to_x(self.playhead, dur, tx, tw);
        let pill_w = if self.playhead >= 3600.0 { 68.0_f32 } else { 52.0_f32 };
        let pill_x = (px - pill_w * 0.5).clamp(tx, (tx + tw - pill_w).max(tx));
        if pos.y >= 0.0 && pos.y < PILL_TOP_H + 4.0 && pos.x >= pill_x && pos.x <= pill_x + pill_w {
            return mouse::Interaction::Grab;
        }
        mouse::Interaction::default()
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let (tx, tw) = track_span(bounds.width);
        let dur = self.duration.max(0.1);
        let x_in = time_to_x(self.trim_in, dur, tx, tw);
        let x_out = time_to_x(self.trim_out, dur, tx, tw);
        let px = time_to_x(self.playhead, dur, tx, tw);

        let cyan = Color::from_rgb8(0x22, 0xD3, 0xEE);
        let cut_red = Color::from_rgb8(0xF8, 0x71, 0x71);
        let accent = if self.trim_mode == TrimMode::CutOut {
            cut_red
        } else {
            cyan
        };
        // High-contrast readable timecode text color on Light #FFFFFF vs Dark #0A0A0A
        let label_accent = if self.dark {
            accent
        } else if self.trim_mode == TrimMode::CutOut {
            Color::from_rgb8(0xB9, 0x1C, 0x1C)
        } else {
            Color::from_rgb8(0x03, 0x69, 0xA1)
        };
        let dim = Color::from_rgba8(0x09, 0x0C, 0x14, if self.dark { 0.72 } else { 0.56 });

        let mut ov = canvas::Frame::new(renderer, bounds.size());

        // Excluded / cut-out shaded overlay
        match self.trim_mode {
            TrimMode::Keep => {
                if x_in > tx {
                    ov.fill_rectangle(
                        Point::new(tx, STRIP_Y),
                        Size::new((x_in - tx).max(0.0), STRIP_H),
                        dim,
                    );
                }
                if x_out < tx + tw {
                    ov.fill_rectangle(
                        Point::new(x_out, STRIP_Y),
                        Size::new((tx + tw - x_out).max(0.0), STRIP_H),
                        dim,
                    );
                }
            }
            TrimMode::CutOut => {
                let w_mid = (x_out - x_in).max(0.0);
                if w_mid > 0.0 {
                    ov.fill_rectangle(
                        Point::new(x_in, STRIP_Y),
                        Size::new(w_mid, STRIP_H),
                        Color::from_rgba8(0xDC, 0x26, 0x26, 0.56),
                    );
                }
            }
        }

        // Active range top/bottom border bars
        let range_w = (x_out - x_in).max(0.0);
        if range_w > 0.0 {
            ov.fill_rectangle(Point::new(x_in, STRIP_Y), Size::new(range_w, 2.5), accent);
            ov.fill_rectangle(
                Point::new(x_in, STRIP_Y + STRIP_H - 2.5),
                Size::new(range_w, 2.5),
                accent,
            );
        }

        // Left & right trim handles with 3-dot grip
        let lx = (x_in - HANDLE_W * 0.5).clamp(tx - HANDLE_W * 0.5, tx + tw - HANDLE_W * 0.5);
        let rx = (x_out - HANDLE_W * 0.5).clamp(tx - HANDLE_W * 0.5, tx + tw - HANDLE_W * 0.5);
        for hx in [lx, rx] {
            ov.fill_rectangle(
                Point::new(hx, STRIP_Y - 1.5),
                Size::new(HANDLE_W, STRIP_H + 3.0),
                accent,
            );
            let cx = hx + HANDLE_W * 0.5;
            for dy in [-8.0_f32, 0.0, 8.0] {
                ov.fill_rectangle(
                    Point::new(cx - 1.2, STRIP_Y + STRIP_H * 0.5 + dy - 1.2),
                    Size::new(2.4, 2.4),
                    Color::from_rgba8(0, 0, 0, 0.58),
                );
            }
        }

        // Bottom timecode labels with anti-overlap guard (skip duplicate when playhead pill shows same value)
        let lbl_w = if dur >= 3600.0 { 66.0_f32 } else { 46.0_f32 };
        let ph_txt = format_timecode(self.playhead);
        let in_txt = format_timecode(self.trim_in);
        let out_txt = format_timecode(self.trim_out);
        let in_x = (x_in - 16.0).clamp(tx, (tx + tw - lbl_w).max(tx));
        let out_x = (x_out - 20.0).clamp(tx, (tx + tw - lbl_w).max(tx));
        if in_txt != ph_txt || (px - x_in).abs() > lbl_w {
            ov.fill_text(Text {
                content: in_txt,
                position: Point::new(in_x, STRIP_Y + STRIP_H + 6.0),
                color: label_accent,
                size: 10.5.into(),
                ..Text::default()
            });
        }
        if (out_x - in_x).abs() > lbl_w + 6.0 && (out_txt != ph_txt || (px - x_out).abs() > lbl_w) {
            ov.fill_text(Text {
                content: out_txt,
                position: Point::new(out_x, STRIP_Y + STRIP_H + 6.0),
                color: label_accent,
                size: 10.5.into(),
                ..Text::default()
            });
        }
        if tw > 180.0 {
            let dur_txt = format_timecode(dur);
            let right_x = (tx + tw - lbl_w).max(tx);
            if (right_x - in_x).abs() > lbl_w + 8.0 && (right_x - out_x).abs() > lbl_w + 8.0 {
                ov.fill_text(Text {
                    content: dur_txt,
                    position: Point::new(right_x, STRIP_Y + STRIP_H + 6.0),
                    color: self.p.muted,
                    size: 10.0.into(),
                    ..Text::default()
                });
            }
        }

        // Vertical white playhead + floating white pill above strip (STRICTLY on top of filmstrip!)
        let ph_c = if self.dark {
            Color::WHITE
        } else {
            Color::from_rgb8(0x11, 0x11, 0x11)
        };
        let ph_fg = if self.dark {
            Color::from_rgb8(0x11, 0x11, 0x11)
        } else {
            Color::WHITE
        };
        ov.stroke(
            &Path::line(
                Point::new(px, PILL_TOP_H - 3.0),
                Point::new(px, STRIP_Y + STRIP_H + 2.0),
            ),
            Stroke::default().with_color(ph_c).with_width(2.0),
        );
        let ph_txt = format_timecode(self.playhead);
        let pill_w = if self.playhead >= 3600.0 { 68.0_f32 } else { 52.0_f32 };
        let pill_h = 19.0_f32;
        let pill_x = (px - pill_w * 0.5).clamp(tx, (tx + tw - pill_w).max(tx));
        let pill_r = Path::rounded_rectangle(
            Point::new(pill_x, 3.0),
            Size::new(pill_w, pill_h),
            9.5.into(),
        );
        ov.fill(&pill_r, Fill::from(ph_c));
        ov.fill_text(Text {
            content: ph_txt,
            position: Point::new(pill_x + pill_w * 0.5, 3.0 + pill_h * 0.5),
            color: ph_fg,
            size: 10.0.into(),
            align_x: iced::alignment::Horizontal::Center.into(),
            align_y: iced::alignment::Vertical::Center,
            ..Text::default()
        });

        vec![ov.into_geometry()]
    }
}

#[allow(clippy::too_many_arguments)]
pub fn trim_timeline<'a>(
    duration: f64,
    trim_in: f64,
    trim_out: f64,
    trim_mode: TrimMode,
    playhead: f64,
    filmstrip: &'a [(iced_image::Handle, u32, u32)],
    p: theme::Palette,
    dark: bool,
) -> Element<'a, TimelineEvent> {
    let base = Canvas::new(BaseStripProgram { filmstrip, dark })
        .width(Length::Fill)
        .height(Length::Fixed(TOTAL_H));

    let overlay = Canvas::new(OverlayStripProgram {
        duration,
        trim_in,
        trim_out,
        trim_mode,
        playhead,
        p,
        dark,
    })
    .width(Length::Fill)
    .height(Length::Fixed(TOTAL_H));

    stack![base, overlay]
        .width(Length::Fill)
        .height(Length::Fixed(TOTAL_H))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_strip_time_pixel_roundtrip_and_guards() {
        assert_eq!(time_to_x(5.0, 0.0, 16.0, 500.0), 16.0);
        assert_eq!(x_to_time(120.0, 0.0, 16.0, 500.0), 0.0);
        let x = time_to_x(40.8, 138.4, 16.0, 900.0);
        let t = x_to_time(x, 138.4, 16.0, 900.0);
        assert!((t - 40.8).abs() < 1e-3, "expected 40.8, got {}", t);
        let hi = x_to_time(99999.0, 60.0, 16.0, 300.0);
        assert!((hi - 60.0).abs() < 1e-4);
        let nan_t = time_to_x(f64::NAN, 60.0, 16.0, 300.0);
        assert_eq!(nan_t, 16.0);
    }
}
