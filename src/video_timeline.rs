use crate::theme;
use hustfy_lib::i18n::Lang;
use hustfy_lib::video_tools::{format_timecode, VideoTimeline};
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Fill, Geometry, Path, Stroke, Text};
use iced::widget::image as iced_image;
use iced::{Color, Element, Length, Point, Rectangle, Size, Theme};

const LABEL_W: f32 = 44.0;
const RULER_H: f32 = 22.0;
const V1_Y: f32 = RULER_H + 6.0;
const V1_H: f32 = 62.0;
const A2_Y: f32 = V1_Y + V1_H + 8.0;
const A2_H: f32 = 30.0;
const TRIM_HIT_W: f32 = 8.0;

#[derive(Debug, Clone)]
pub enum TimelineEvent {
    Seek(f64),
    SelectClip {
        idx: usize,
        seek_t: f64,
    },
    TrimClip {
        idx: usize,
        new_in: f64,
        new_out: f64,
    },
    TrimCommit,
    SelectAudioTrack,
    ScrollBy(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Playhead,
    TrimLeft(usize),
    TrimRight(usize),
}

#[derive(Default)]
pub struct TimelineState {
    drag: Option<DragKind>,
    drag_orig_in: f64,
    drag_orig_out: f64,
    drag_orig_t: f64,
}

pub fn time_to_x(t: f64, total_dur: f64, track_w: f32, zoom: f32, scroll: f32) -> f32 {
    if total_dur <= 0.0 || !t.is_finite() || track_w <= 1.0 {
        return LABEL_W;
    }
    let z = if zoom.is_finite() { zoom.clamp(1.0, 10.0) } else { 1.0 };
    let content_w = track_w * z;
    let max_scroll = (content_w - track_w).max(0.0);
    let sc = if scroll.is_finite() {
        scroll.clamp(0.0, max_scroll)
    } else {
        0.0
    };
    LABEL_W + ((t.clamp(0.0, total_dur) / total_dur) as f32) * content_w - sc
}

pub fn x_to_time(x: f32, total_dur: f64, track_w: f32, zoom: f32, scroll: f32) -> f64 {
    if total_dur <= 0.0 || !x.is_finite() || track_w <= 1.0 {
        return 0.0;
    }
    let z = if zoom.is_finite() { zoom.clamp(1.0, 10.0) } else { 1.0 };
    let content_w = (track_w * z).max(1.0);
    let max_scroll = (content_w - track_w).max(0.0);
    let sc = if scroll.is_finite() {
        scroll.clamp(0.0, max_scroll)
    } else {
        0.0
    };
    let rel = ((x - LABEL_W + sc) / content_w).clamp(0.0, 1.0) as f64;
    rel * total_dur
}

struct TimelineProgram<'a> {
    timeline: &'a VideoTimeline,
    filmstrips: &'a [Vec<(iced_image::Handle, u32, u32)>],
    playhead: f64,
    selected_clip: Option<usize>,
    audio_selected: bool,
    zoom: f32,
    scroll: f32,
    p: theme::Palette,
    dark: bool,
    lang: Lang,
}

impl<'a> canvas::Program<TimelineEvent> for TimelineProgram<'a> {
    type State = TimelineState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<TimelineEvent>> {
        let track_w = (bounds.width - LABEL_W - 8.0).max(1.0);
        let total = self.timeline.total_duration();
        let pos = cursor.position_in(bounds)?;

        match event {
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let (dx, dy) = match delta {
                    mouse::ScrollDelta::Lines { x, y } => (*x * 36.0, *y * 36.0),
                    mouse::ScrollDelta::Pixels { x, y } => (*x, *y),
                };
                if dx.abs() > 0.1 {
                    return Some(canvas::Action::publish(TimelineEvent::ScrollBy(-dx)).and_capture());
                }
                if dy.abs() > 0.1 {
                    return Some(canvas::Action::publish(TimelineEvent::ScrollBy(-dy)).and_capture());
                }
                None
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if pos.x < LABEL_W {
                    return None;
                }
                // 1. Check ruler click -> scrub playhead
                if pos.y <= RULER_H {
                    state.drag = Some(DragKind::Playhead);
                    let t = x_to_time(pos.x, total, track_w, self.zoom, self.scroll);
                    return Some(canvas::Action::publish(TimelineEvent::Seek(t)).and_capture());
                }
                // 2. Check V1 clip blocks & trim edge handles
                if pos.y >= V1_Y && pos.y <= V1_Y + V1_H {
                    for i in 0..self.timeline.clips.len() {
                        let Some((s, e)) = self.timeline.clip_timeline_span(i) else {
                            continue;
                        };
                        let x0 = time_to_x(s, total, track_w, self.zoom, self.scroll);
                        let x1 = time_to_x(e, total, track_w, self.zoom, self.scroll);
                        if pos.x >= x0 - 2.0 && pos.x <= x1 + 2.0 {
                            let clip = &self.timeline.clips[i];
                            if self.selected_clip == Some(i) && (x1 - x0) >= 20.0 {
                                if (pos.x - x0).abs() <= TRIM_HIT_W {
                                    state.drag = Some(DragKind::TrimLeft(i));
                                    state.drag_orig_in = clip.src_in;
                                    state.drag_orig_out = clip.src_out;
                                    state.drag_orig_t =
                                        x_to_time(pos.x, total, track_w, self.zoom, self.scroll);
                                    let seek_t =
                                        x_to_time(pos.x, total, track_w, self.zoom, self.scroll);
                                    return Some(
                                        canvas::Action::publish(TimelineEvent::SelectClip {
                                            idx: i,
                                            seek_t,
                                        })
                                        .and_capture(),
                                    );
                                }
                                if (pos.x - x1).abs() <= TRIM_HIT_W {
                                    state.drag = Some(DragKind::TrimRight(i));
                                    state.drag_orig_in = clip.src_in;
                                    state.drag_orig_out = clip.src_out;
                                    state.drag_orig_t =
                                        x_to_time(pos.x, total, track_w, self.zoom, self.scroll);
                                    let seek_t = state.drag_orig_t;
                                    return Some(
                                        canvas::Action::publish(TimelineEvent::SelectClip {
                                            idx: i,
                                            seek_t,
                                        })
                                        .and_capture(),
                                    );
                                }
                            }
                            let t = x_to_time(pos.x, total, track_w, self.zoom, self.scroll);
                            state.drag = Some(DragKind::Playhead);
                            return Some(
                                canvas::Action::publish(TimelineEvent::SelectClip {
                                    idx: i,
                                    seek_t: t,
                                })
                                .and_capture(),
                            );
                        }
                    }
                    let t = x_to_time(pos.x, total, track_w, self.zoom, self.scroll);
                    state.drag = Some(DragKind::Playhead);
                    return Some(canvas::Action::publish(TimelineEvent::Seek(t)).and_capture());
                }
                // 3. Check A2 audio track
                if pos.y >= A2_Y && pos.y <= A2_Y + A2_H && self.timeline.audio_track.is_some() {
                    return Some(
                        canvas::Action::publish(TimelineEvent::SelectAudioTrack).and_capture(),
                    );
                }
                None
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let kind = state.drag?;
                let cur_t = x_to_time(pos.x, total, track_w, self.zoom, self.scroll);
                match kind {
                    DragKind::Playhead => {
                        Some(canvas::Action::publish(TimelineEvent::Seek(cur_t)).and_capture())
                    }
                    DragKind::TrimLeft(idx) => {
                        let clip = self.timeline.clips.get(idx)?;
                        let spd = clip.speed.clamp(0.25, 4.0) as f64;
                        let delta_src = (cur_t - state.drag_orig_t) * spd;
                        let new_in = state.drag_orig_in + delta_src;
                        Some(
                            canvas::Action::publish(TimelineEvent::TrimClip {
                                idx,
                                new_in,
                                new_out: state.drag_orig_out,
                            })
                            .and_capture(),
                        )
                    }
                    DragKind::TrimRight(idx) => {
                        let clip = self.timeline.clips.get(idx)?;
                        let spd = clip.speed.clamp(0.25, 4.0) as f64;
                        let delta_src = (cur_t - state.drag_orig_t) * spd;
                        let new_out = state.drag_orig_out + delta_src;
                        Some(
                            canvas::Action::publish(TimelineEvent::TrimClip {
                                idx,
                                new_in: state.drag_orig_in,
                                new_out,
                            })
                            .and_capture(),
                        )
                    }
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if let Some(kind) = state.drag.take() {
                    if matches!(kind, DragKind::TrimLeft(_) | DragKind::TrimRight(_)) {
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
                DragKind::TrimLeft(_) | DragKind::TrimRight(_) => {
                    mouse::Interaction::ResizingHorizontally
                }
            };
        }
        let Some(pos) = cursor.position_in(bounds) else {
            return mouse::Interaction::default();
        };
        let track_w = (bounds.width - LABEL_W - 8.0).max(1.0);
        let total = self.timeline.total_duration();
        if pos.x >= LABEL_W && pos.y >= V1_Y && pos.y <= V1_Y + V1_H {
            if let Some(sel) = self.selected_clip {
                if let Some((s, e)) = self.timeline.clip_timeline_span(sel) {
                    let x0 = time_to_x(s, total, track_w, self.zoom, self.scroll);
                    let x1 = time_to_x(e, total, track_w, self.zoom, self.scroll);
                    if (x1 - x0) >= 20.0
                        && ((pos.x - x0).abs() <= TRIM_HIT_W || (pos.x - x1).abs() <= TRIM_HIT_W)
                    {
                        return mouse::Interaction::ResizingHorizontally;
                    }
                }
            }
            return mouse::Interaction::Pointer;
        }
        if pos.x >= LABEL_W && pos.y <= RULER_H {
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
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let track_w = (bounds.width - LABEL_W - 8.0).max(1.0);
        let total = self.timeline.total_duration().max(0.0);

        let bg = if self.dark {
            Color::from_rgb8(0x11, 0x11, 0x13)
        } else {
            Color::from_rgb8(0xF4, 0xF4, 0xF5)
        };
        let lane_bg = if self.dark {
            Color::from_rgb8(0x1A, 0x1A, 0x1E)
        } else {
            Color::from_rgb8(0xE8, 0xE8, 0xEC)
        };
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), Fill::from(bg));

        // Track lanes
        frame.fill_rectangle(Point::new(LABEL_W, V1_Y), Size::new(track_w, V1_H), lane_bg);
        frame.fill_rectangle(Point::new(LABEL_W, A2_Y), Size::new(track_w, A2_H), lane_bg);

        // Track header labels
        frame.fill_text(Text {
            content: "V1".into(),
            position: Point::new(14.0, V1_Y + V1_H * 0.5 - 6.0),
            color: self.p.muted,
            size: 11.5.into(),
            ..Text::default()
        });
        frame.fill_text(Text {
            content: "A2".into(),
            position: Point::new(14.0, A2_Y + A2_H * 0.5 - 6.0),
            color: self.p.muted,
            size: 11.5.into(),
            ..Text::default()
        });

        // Ruler divider
        frame.stroke(
            &Path::line(Point::new(0.0, RULER_H), Point::new(bounds.width, RULER_H)),
            Stroke::default().with_color(self.p.border).with_width(1.0),
        );

        let clip_rect = Rectangle::new(
            Point::new(LABEL_W, 0.0),
            Size::new(track_w, bounds.height),
        );
        frame.with_clip(clip_rect, |frame| {
            // Adaptive ruler ticks
            if total > 0.0 {
                let step = choose_tick_step(total / self.zoom.clamp(1.0, 10.0) as f64);
                let mut t = 0.0;
                while t <= total + 0.001 {
                    let x = time_to_x(t, total, track_w, self.zoom, self.scroll);
                    if x >= LABEL_W - 20.0 && x <= bounds.width + 20.0 {
                        frame.stroke(
                            &Path::line(Point::new(x, RULER_H - 7.0), Point::new(x, RULER_H)),
                            Stroke::default().with_color(self.p.muted).with_width(1.0),
                        );
                        frame.fill_text(Text {
                            content: format_timecode(t),
                            position: Point::new(x + 3.0, 4.0),
                            color: self.p.muted,
                            size: 10.0.into(),
                            ..Text::default()
                        });
                    }
                    t += step;
                }
            }

            // V1 clip blocks
            for (i, clip) in self.timeline.clips.iter().enumerate() {
                let Some((s, e)) = self.timeline.clip_timeline_span(i) else {
                    continue;
                };
                let x0 = time_to_x(s, total, track_w, self.zoom, self.scroll);
                let x1 = time_to_x(e, total, track_w, self.zoom, self.scroll);
                let w = (x1 - x0 - 1.5).max(4.0);
                let selected = self.selected_clip == Some(i);
                let block_bg = if selected {
                    Color::from_rgba8(0x25, 0x63, 0xEB, if self.dark { 0.35 } else { 0.22 })
                } else if self.dark {
                    Color::from_rgb8(0x2A, 0x2A, 0x32)
                } else {
                    Color::from_rgb8(0xD4, 0xD4, 0xDC)
                };
                let r_clip = Rectangle::new(Point::new(x0, V1_Y + 2.0), Size::new(w, V1_H - 4.0));
                frame.fill_rectangle(r_clip.position(), r_clip.size(), Fill::from(block_bg));

                // Optional thumbnail strip tiled inside clip block
                if let Some(thumbs) = self.filmstrips.get(clip.source_idx) {
                    if !thumbs.is_empty() && w > 28.0 {
                        let tw = 58.0_f32;
                        let count = ((w / tw).ceil() as usize).max(1);
                        frame.with_clip(r_clip, |cf| {
                            for k in 0..count {
                                let frac = (k as f32 + 0.5) / count as f32;
                                let ti = ((frac * thumbs.len() as f32) as usize)
                                    .min(thumbs.len() - 1);
                                let (ref handle, _, _) = thumbs[ti];
                                cf.draw_image(
                                    Rectangle::new(
                                        Point::new(x0 + k as f32 * tw, V1_Y + 2.0),
                                        Size::new(tw, V1_H - 4.0),
                                    ),
                                    canvas::Image::new(handle.clone()).opacity(0.45_f32),
                                );
                            }
                        });
                    }
                }

                // Clip border & trim handles
                let border_c = if selected {
                    Color::from_rgb8(0x3B, 0x82, 0xF6)
                } else {
                    self.p.border
                };
                frame.stroke(
                    &Path::rectangle(r_clip.position(), r_clip.size()),
                    Stroke::default()
                        .with_color(border_c)
                        .with_width(if selected { 2.0 } else { 1.0 }),
                );
                if selected && w >= 20.0 {
                    let hc = Color::from_rgb8(0x93, 0xC5, 0xFD);
                    frame.fill_rectangle(Point::new(x0, V1_Y + 2.0), Size::new(4.5, V1_H - 4.0), hc);
                    frame.fill_rectangle(
                        Point::new(x0 + w - 4.5, V1_Y + 2.0),
                        Size::new(4.5, V1_H - 4.0),
                        hc,
                    );
                }
                if w > 34.0 {
                    let src_name = self
                        .timeline
                        .sources
                        .get(clip.source_idx)
                        .map(|s| s.name.as_str())
                        .unwrap_or("clip");
                    let label = format!("{} · {}", truncate_chars(src_name, 16), format_timecode(e - s));
                    frame.fill_text(Text {
                        content: label,
                        position: Point::new(x0 + 8.0, V1_Y + V1_H - 19.0),
                        color: if self.dark { Color::WHITE } else { self.p.text },
                        size: 10.5.into(),
                        ..Text::default()
                    });
                }
            }

            // A2 Audio track block
            if let Some(ref a2) = self.timeline.audio_track {
                let dur = if a2.loop_to_fit {
                    total
                } else {
                    a2.effective_duration().min(total.max(0.1))
                };
                let x0 = time_to_x(0.0, total, track_w, self.zoom, self.scroll);
                let x1 = time_to_x(dur, total, track_w, self.zoom, self.scroll);
                let w = (x1 - x0).max(16.0);
                let bg_a = if self.audio_selected {
                    Color::from_rgba8(0x10, 0xB9, 0x81, 0.38)
                } else {
                    Color::from_rgba8(0x10, 0xB9, 0x81, 0.22)
                };
                frame.fill_rectangle(Point::new(x0, A2_Y + 2.0), Size::new(w, A2_H - 4.0), bg_a);
                frame.stroke(
                    &Path::rectangle(Point::new(x0, A2_Y + 2.0), Size::new(w, A2_H - 4.0)),
                    Stroke::default()
                        .with_color(Color::from_rgb8(0x10, 0xB9, 0x81))
                        .with_width(if self.audio_selected { 1.8 } else { 1.0 }),
                );
                frame.fill_text(Text {
                    content: format!(
                        "{}{}",
                        truncate_chars(&a2.name, 26),
                        if a2.muted {
                            self.lang.pick(" (muted)", " (tắt tiếng)")
                        } else {
                            ""
                        }
                    ),
                    position: Point::new(x0 + 8.0, A2_Y + 8.0),
                    color: if self.dark { Color::WHITE } else { self.p.text },
                    size: 10.5.into(),
                    ..Text::default()
                });
            } else {
                frame.fill_text(Text {
                    content: self
                        .lang
                        .pick("Optional background audio (Track A2)", "Nhạc nền tùy chọn (Track A2)")
                        .into(),
                    position: Point::new(LABEL_W + 10.0, A2_Y + 9.0),
                    color: self.p.muted,
                    size: 10.5.into(),
                    ..Text::default()
                });
            }

            // Red playhead line + top handle
            if total > 0.0 {
                let px = time_to_x(self.playhead, total, track_w, self.zoom, self.scroll);
                let red = Color::from_rgb8(0xEF, 0x44, 0x44);
                frame.stroke(
                    &Path::line(Point::new(px, 0.0), Point::new(px, bounds.height)),
                    Stroke::default().with_color(red).with_width(1.8),
                );
                let head = Path::new(|b| {
                    b.move_to(Point::new(px - 6.0, 0.0));
                    b.line_to(Point::new(px + 6.0, 0.0));
                    b.line_to(Point::new(px, 9.0));
                    b.close();
                });
                frame.fill(&head, Fill::from(red));
            }
        });

        vec![frame.into_geometry()]
    }
}

fn choose_tick_step(visible_secs: f64) -> f64 {
    if visible_secs <= 6.0 {
        1.0
    } else if visible_secs <= 18.0 {
        2.0
    } else if visible_secs <= 45.0 {
        5.0
    } else if visible_secs <= 120.0 {
        10.0
    } else if visible_secs <= 300.0 {
        30.0
    } else {
        60.0
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn timeline_canvas<'a>(
    timeline: &'a VideoTimeline,
    filmstrips: &'a [Vec<(iced_image::Handle, u32, u32)>],
    playhead: f64,
    selected_clip: Option<usize>,
    audio_selected: bool,
    zoom: f32,
    scroll: f32,
    p: theme::Palette,
    dark: bool,
    lang: Lang,
) -> Element<'a, TimelineEvent> {
    Canvas::new(TimelineProgram {
        timeline,
        filmstrips,
        playhead,
        selected_clip,
        audio_selected,
        zoom,
        scroll,
        p,
        dark,
        lang,
    })
    .width(Length::Fill)
    .height(Length::Fixed(A2_Y + A2_H + 8.0))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_time_roundtrip_and_zero_guards() {
        assert_eq!(time_to_x(5.0, 0.0, 500.0, 1.0, 0.0), LABEL_W);
        assert_eq!(x_to_time(120.0, 0.0, 500.0, 1.0, 0.0), 0.0);
        let x = time_to_x(25.0, 100.0, 400.0, 2.0, 100.0);
        let t = x_to_time(x, 100.0, 400.0, 2.0, 100.0);
        assert!((t - 25.0).abs() < 1e-4, "expected 25.0, got {}", t);
        // Clamp out-of-range scroll/zoom/time cleanly
        let edge = x_to_time(99999.0, 60.0, 300.0, f32::NAN, f32::NEG_INFINITY);
        assert!((edge - 60.0).abs() < 1e-4);
    }

    #[test]
    fn truncate_handles_vietnamese_utf8() {
        assert_eq!(truncate_chars("video_tiếng_việt_dài.mp4", 10), "video_tiến…");
    }
}
