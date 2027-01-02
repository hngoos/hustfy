use crate::theme;
use hustfy_lib::i18n::Lang;
use hustfy_lib::video_tools::{format_timecode, VideoTimeline};
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Fill, Geometry, Path, Stroke, Text};
use iced::widget::image as iced_image;
use iced::{Color, Element, Length, Point, Rectangle, Size, Theme};

const LABEL_W: f32 = 86.0;
const RULER_H: f32 = 24.0;
const V1_Y: f32 = RULER_H + 6.0;
const V1_H: f32 = 58.0;
const A_START_Y: f32 = V1_Y + V1_H + 8.0;
const A_H: f32 = 38.0;
const A_GAP: f32 = 5.0;
const A_STRIDE: f32 = A_H + A_GAP;
const TRIM_HIT_W: f32 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineTool {
    Select,
    Blade,
}

#[derive(Debug, Clone)]
pub enum TimelineEvent {
    Seek(f64),
    SelectClip {
        clip_id: u64,
        seek_t: f64,
    },
    BladeSplit {
        clip_id: u64,
        t: f64,
    },
    TrimClip {
        clip_id: u64,
        new_in: f64,
        new_out: f64,
    },
    TrimCommit,
    ToggleTrackMute(usize),
    ToggleTrackSolo(usize),
    ScrollBy(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Playhead,
    TrimLeft(u64),
    TrimRight(u64),
}

#[derive(Default)]
pub struct TimelineState {
    drag: Option<DragKind>,
    drag_orig_in: f64,
    drag_orig_out: f64,
    drag_orig_t: f64,
    hover_x: Option<f32>,
    hover_y: Option<f32>,
}

pub fn time_to_x(t: f64, total_dur: f64, track_w: f32, zoom: f32, scroll: f32) -> f32 {
    if total_dur <= 0.0 || !t.is_finite() || track_w <= 1.0 {
        return LABEL_W;
    }
    let z = if zoom.is_finite() {
        zoom.clamp(1.0, 10.0)
    } else {
        1.0
    };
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
    let z = if zoom.is_finite() {
        zoom.clamp(1.0, 10.0)
    } else {
        1.0
    };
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

fn audio_lane_y(track_idx: usize) -> f32 {
    A_START_Y + (track_idx as f32) * A_STRIDE
}

fn mute_btn_rect(lane_y: f32) -> Rectangle {
    Rectangle::new(Point::new(36.0, lane_y + (A_H - 18.0) * 0.5), Size::new(20.0, 18.0))
}

fn solo_btn_rect(lane_y: f32) -> Rectangle {
    Rectangle::new(Point::new(59.0, lane_y + (A_H - 18.0) * 0.5), Size::new(20.0, 18.0))
}

struct TimelineProgram<'a> {
    timeline: &'a VideoTimeline,
    filmstrips: &'a [Vec<(iced_image::Handle, u32, u32)>],
    playhead: f64,
    selected_clip_id: Option<u64>,
    tool: TimelineTool,
    zoom: f32,
    scroll: f32,
    p: theme::Palette,
    dark: bool,
    lang: Lang,
}

impl<'a> TimelineProgram<'a> {
    fn hit_clip_at(&self, pos: Point, track_w: f32, total: f64) -> Option<(u64, f64, f64, f32, f32)> {
        if pos.y >= V1_Y && pos.y <= V1_Y + V1_H {
            for c in &self.timeline.video_clips {
                let x0 = time_to_x(c.timeline_start, total, track_w, self.zoom, self.scroll);
                let x1 = time_to_x(c.timeline_end(), total, track_w, self.zoom, self.scroll);
                if pos.x >= x0 - 2.0 && pos.x <= x1 + 2.0 {
                    return Some((c.id, c.src_in, c.src_out, x0, x1));
                }
            }
        }
        let n_tracks = self.timeline.visible_audio_track_count();
        for t_idx in 0..n_tracks {
            let ly = audio_lane_y(t_idx);
            if pos.y >= ly && pos.y <= ly + A_H {
                for c in self.timeline.audio_clips.iter().filter(|a| a.track_idx == t_idx) {
                    let x0 = time_to_x(c.timeline_start, total, track_w, self.zoom, self.scroll);
                    let x1 = time_to_x(c.timeline_end(), total, track_w, self.zoom, self.scroll);
                    if pos.x >= x0 - 2.0 && pos.x <= x1 + 2.0 {
                        return Some((c.id, c.src_in, c.src_out, x0, x1));
                    }
                }
            }
        }
        None
    }

    fn clip_speed(&self, clip_id: u64) -> f64 {
        if let Some(v) = self.timeline.video_clips.iter().find(|c| c.id == clip_id) {
            return v.speed.clamp(0.25, 4.0) as f64;
        }
        self.timeline
            .audio_clips
            .iter()
            .find(|c| c.id == clip_id)
            .map(|c| c.speed.clamp(0.25, 4.0) as f64)
            .unwrap_or(1.0)
    }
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
        let n_tracks = self.timeline.visible_audio_track_count();

        match event {
            Event::Mouse(mouse::Event::CursorLeft) => {
                state.hover_x = None;
                state.hover_y = None;
                Some(canvas::Action::request_redraw())
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let _ = cursor.position_in(bounds)?;
                let (dx, dy) = match delta {
                    mouse::ScrollDelta::Lines { x, y } => (*x * 36.0, *y * 36.0),
                    mouse::ScrollDelta::Pixels { x, y } => (*x, *y),
                };
                if dx.abs() > 0.1 {
                    return Some(
                        canvas::Action::publish(TimelineEvent::ScrollBy(-dx)).and_capture(),
                    );
                }
                if dy.abs() > 0.1 {
                    return Some(
                        canvas::Action::publish(TimelineEvent::ScrollBy(-dy)).and_capture(),
                    );
                }
                None
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let pos = cursor.position_in(bounds)?;
                // 1. Track header Mute / Solo pills
                if pos.x < LABEL_W {
                    for t_idx in 0..n_tracks {
                        let ly = audio_lane_y(t_idx);
                        if mute_btn_rect(ly).contains(pos) {
                            return Some(
                                canvas::Action::publish(TimelineEvent::ToggleTrackMute(t_idx))
                                    .and_capture(),
                            );
                        }
                        if solo_btn_rect(ly).contains(pos) {
                            return Some(
                                canvas::Action::publish(TimelineEvent::ToggleTrackSolo(t_idx))
                                    .and_capture(),
                            );
                        }
                    }
                    return None;
                }

                let t = x_to_time(pos.x, total, track_w, self.zoom, self.scroll);

                // 2. Ruler click -> scrub playhead
                if pos.y <= RULER_H {
                    state.drag = Some(DragKind::Playhead);
                    return Some(canvas::Action::publish(TimelineEvent::Seek(t)).and_capture());
                }

                // 3. Clip hit
                if let Some((clip_id, src_in, src_out, x0, x1)) =
                    self.hit_clip_at(pos, track_w, total)
                {
                    if self.tool == TimelineTool::Blade {
                        return Some(
                            canvas::Action::publish(TimelineEvent::BladeSplit { clip_id, t })
                                .and_capture(),
                        );
                    }
                    if self.selected_clip_id == Some(clip_id) && (x1 - x0) >= 20.0 {
                        if (pos.x - x0).abs() <= TRIM_HIT_W {
                            state.drag = Some(DragKind::TrimLeft(clip_id));
                            state.drag_orig_in = src_in;
                            state.drag_orig_out = src_out;
                            state.drag_orig_t = t;
                            return Some(
                                canvas::Action::publish(TimelineEvent::SelectClip {
                                    clip_id,
                                    seek_t: t,
                                })
                                .and_capture(),
                            );
                        }
                        if (pos.x - x1).abs() <= TRIM_HIT_W {
                            state.drag = Some(DragKind::TrimRight(clip_id));
                            state.drag_orig_in = src_in;
                            state.drag_orig_out = src_out;
                            state.drag_orig_t = t;
                            return Some(
                                canvas::Action::publish(TimelineEvent::SelectClip {
                                    clip_id,
                                    seek_t: t,
                                })
                                .and_capture(),
                            );
                        }
                    }
                    state.drag = Some(DragKind::Playhead);
                    return Some(
                        canvas::Action::publish(TimelineEvent::SelectClip {
                            clip_id,
                            seek_t: t,
                        })
                        .and_capture(),
                    );
                }

                // 4. Empty lane click -> seek/scrub playhead
                state.drag = Some(DragKind::Playhead);
                Some(canvas::Action::publish(TimelineEvent::Seek(t)).and_capture())
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let pos = cursor.position_in(bounds)?;
                state.hover_x = Some(pos.x);
                state.hover_y = Some(pos.y);

                let Some(kind) = state.drag else {
                    if self.tool == TimelineTool::Blade && pos.x >= LABEL_W {
                        return Some(canvas::Action::request_redraw());
                    }
                    return None;
                };
                let cur_t = x_to_time(pos.x, total, track_w, self.zoom, self.scroll);
                match kind {
                    DragKind::Playhead => {
                        Some(canvas::Action::publish(TimelineEvent::Seek(cur_t)).and_capture())
                    }
                    DragKind::TrimLeft(clip_id) => {
                        let spd = self.clip_speed(clip_id);
                        let delta_src = (cur_t - state.drag_orig_t) * spd;
                        let new_in = state.drag_orig_in + delta_src;
                        Some(
                            canvas::Action::publish(TimelineEvent::TrimClip {
                                clip_id,
                                new_in,
                                new_out: state.drag_orig_out,
                            })
                            .and_capture(),
                        )
                    }
                    DragKind::TrimRight(clip_id) => {
                        let spd = self.clip_speed(clip_id);
                        let delta_src = (cur_t - state.drag_orig_t) * spd;
                        let new_out = state.drag_orig_out + delta_src;
                        Some(
                            canvas::Action::publish(TimelineEvent::TrimClip {
                                clip_id,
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
        let n_tracks = self.timeline.visible_audio_track_count();
        if pos.x < LABEL_W {
            for t_idx in 0..n_tracks {
                let ly = audio_lane_y(t_idx);
                if mute_btn_rect(ly).contains(pos) || solo_btn_rect(ly).contains(pos) {
                    return mouse::Interaction::Pointer;
                }
            }
            return mouse::Interaction::default();
        }
        if pos.y <= RULER_H {
            return mouse::Interaction::Grab;
        }
        let track_w = (bounds.width - LABEL_W - 8.0).max(1.0);
        let total = self.timeline.total_duration();
        if let Some((clip_id, _, _, x0, x1)) = self.hit_clip_at(pos, track_w, total) {
            if self.tool == TimelineTool::Blade {
                return mouse::Interaction::Crosshair;
            }
            if self.selected_clip_id == Some(clip_id)
                && (x1 - x0) >= 20.0
                && ((pos.x - x0).abs() <= TRIM_HIT_W || (pos.x - x1).abs() <= TRIM_HIT_W)
            {
                return mouse::Interaction::ResizingHorizontally;
            }
            return mouse::Interaction::Pointer;
        }
        mouse::Interaction::default()
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let track_w = (bounds.width - LABEL_W - 8.0).max(1.0);
        let total = self.timeline.total_duration().max(0.0);
        let n_tracks = self.timeline.visible_audio_track_count();
        let any_solo = self.timeline.audio_tracks.iter().any(|t| t.solo);

        let bg = if self.dark {
            Color::from_rgb8(0x10, 0x10, 0x12)
        } else {
            Color::from_rgb8(0xF4, 0xF4, 0xF5)
        };
        let header_bg = if self.dark {
            Color::from_rgb8(0x15, 0x15, 0x18)
        } else {
            Color::from_rgb8(0xEB, 0xEB, 0xEF)
        };
        let lane_bg = if self.dark {
            Color::from_rgb8(0x19, 0x19, 0x1D)
        } else {
            Color::from_rgb8(0xE6, 0xE6, 0xEB)
        };

        // Layer 0: backgrounds, track headers, ruler ticks, filmstrip thumbnails & clip fills
        let mut base = canvas::Frame::new(renderer, bounds.size());
        // Layer 1: crisp borders, trim handles, linked indicators, blade line & red PLAYHEAD (always on top!)
        let mut overlay = canvas::Frame::new(renderer, bounds.size());

        base.fill_rectangle(Point::ORIGIN, bounds.size(), Fill::from(bg));
        base.fill_rectangle(Point::ORIGIN, Size::new(LABEL_W - 1.0, bounds.height), Fill::from(header_bg));
        base.stroke(
            &Path::line(Point::new(LABEL_W - 1.0, 0.0), Point::new(LABEL_W - 1.0, bounds.height)),
            Stroke::default().with_color(self.p.border).with_width(1.0),
        );

        // V1 lane & header
        base.fill_rectangle(Point::new(LABEL_W, V1_Y), Size::new(track_w, V1_H), lane_bg);
        base.fill_text(Text {
            content: "V1".into(),
            position: Point::new(12.0, V1_Y + V1_H * 0.5 - 6.0),
            color: Color::from_rgb8(0x60, 0xA5, 0xFA),
            size: 11.5.into(),
            ..Text::default()
        });

        // Audio lanes A1, A2, A3... + M / S header pills
        for t_idx in 0..n_tracks {
            let ly = audio_lane_y(t_idx);
            let meta = self.timeline.audio_tracks.get(t_idx);
            let is_muted = meta.is_some_and(|m| m.muted);
            let is_solo = meta.is_some_and(|m| m.solo);
            let audible = self.timeline.is_audio_track_audible(t_idx);

            base.fill_rectangle(Point::new(LABEL_W, ly), Size::new(track_w, A_H), lane_bg);
            base.fill_text(Text {
                content: format!("A{}", t_idx + 1),
                position: Point::new(12.0, ly + A_H * 0.5 - 6.0),
                color: if audible {
                    Color::from_rgb8(0x34, 0xD3, 0x99)
                } else {
                    self.p.muted
                },
                size: 11.0.into(),
                ..Text::default()
            });

            // Mute pill
            let mr = mute_btn_rect(ly);
            let m_fill = if is_muted {
                Color::from_rgb8(0xDC, 0x26, 0x26)
            } else if self.dark {
                Color::from_rgb8(0x26, 0x26, 0x2B)
            } else {
                Color::from_rgb8(0xD4, 0xD4, 0xDC)
            };
            base.fill_rectangle(mr.position(), mr.size(), Fill::from(m_fill));
            base.fill_text(Text {
                content: "M".into(),
                position: Point::new(mr.x + 5.5, mr.y + 3.0),
                color: if is_muted { Color::WHITE } else { self.p.muted },
                size: 10.0.into(),
                ..Text::default()
            });

            // Solo pill
            let sr = solo_btn_rect(ly);
            let s_fill = if is_solo {
                Color::from_rgb8(0xD9, 0x77, 0x06)
            } else if self.dark {
                Color::from_rgb8(0x26, 0x26, 0x2B)
            } else {
                Color::from_rgb8(0xD4, 0xD4, 0xDC)
            };
            base.fill_rectangle(sr.position(), sr.size(), Fill::from(s_fill));
            base.fill_text(Text {
                content: "S".into(),
                position: Point::new(sr.x + 6.5, sr.y + 3.0),
                color: if is_solo { Color::WHITE } else { self.p.muted },
                size: 10.0.into(),
                ..Text::default()
            });
        }

        // Ruler divider
        base.stroke(
            &Path::line(Point::new(0.0, RULER_H), Point::new(bounds.width, RULER_H)),
            Stroke::default().with_color(self.p.border).with_width(1.0),
        );

        let clip_rect = Rectangle::new(Point::new(LABEL_W, 0.0), Size::new(track_w, bounds.height));
        base.with_clip(clip_rect, |b| {
            // Adaptive ruler ticks
            if total > 0.0 {
                let step = choose_tick_step(total / self.zoom.clamp(1.0, 10.0) as f64);
                let mut t = 0.0;
                while t <= total + 0.001 {
                    let x = time_to_x(t, total, track_w, self.zoom, self.scroll);
                    if x >= LABEL_W - 20.0 && x <= bounds.width + 20.0 {
                        b.stroke(
                            &Path::line(Point::new(x, RULER_H - 7.0), Point::new(x, RULER_H)),
                            Stroke::default().with_color(self.p.muted).with_width(1.0),
                        );
                        b.fill_text(Text {
                            content: format_timecode(t),
                            position: Point::new(x + 3.0, 5.0),
                            color: self.p.muted,
                            size: 10.0.into(),
                            ..Text::default()
                        });
                    }
                    t += step;
                }
            }

            // V1 clip fills + filmstrips
            for clip in &self.timeline.video_clips {
                let x0 = time_to_x(clip.timeline_start, total, track_w, self.zoom, self.scroll);
                let x1 = time_to_x(clip.timeline_end(), total, track_w, self.zoom, self.scroll);
                let w = (x1 - x0 - 1.5).max(4.0);
                let selected = self.selected_clip_id == Some(clip.id);
                let r_clip = Rectangle::new(Point::new(x0, V1_Y + 2.0), Size::new(w, V1_H - 4.0));
                let block_bg = if selected {
                    Color::from_rgba8(0x25, 0x63, 0xEB, if self.dark { 0.42 } else { 0.25 })
                } else if self.dark {
                    Color::from_rgb8(0x27, 0x2F, 0x42)
                } else {
                    Color::from_rgb8(0xD0, 0xDC, 0xF0)
                };
                b.fill_rectangle(r_clip.position(), r_clip.size(), Fill::from(block_bg));

                if let Some(thumbs) = self.filmstrips.get(clip.source_idx) {
                    if !thumbs.is_empty() && w > 24.0 {
                        let tw = 56.0_f32;
                        let count = ((w / tw).ceil() as usize).max(1);
                        b.with_clip(r_clip, |cf| {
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
                                    canvas::Image::new(handle.clone()).opacity(0.62_f32),
                                );
                            }
                        });
                    }
                }
            }

            // Empty lane hints for audio
            for t_idx in 0..n_tracks {
                let has_clips = self.timeline.audio_clips.iter().any(|c| c.track_idx == t_idx);
                if !has_clips {
                    let ly = audio_lane_y(t_idx);
                    b.fill_text(Text {
                        content: self
                            .lang
                            .pick("Empty audio track", "Track âm thanh trống")
                            .into(),
                        position: Point::new(LABEL_W + 10.0, ly + A_H * 0.5 - 5.5),
                        color: Color::from_rgba8(0x8A, 0x8A, 0x93, 0.5),
                        size: 10.0.into(),
                        ..Text::default()
                    });
                }
            }

            // Audio clip fills
            for clip in &self.timeline.audio_clips {
                let ly = audio_lane_y(clip.track_idx);
                let x0 = time_to_x(clip.timeline_start, total, track_w, self.zoom, self.scroll);
                let x1 = time_to_x(clip.timeline_end(), total, track_w, self.zoom, self.scroll);
                let w = (x1 - x0 - 1.5).max(4.0);
                let audible = self.timeline.is_audio_track_audible(clip.track_idx) && !clip.muted;
                let selected = self.selected_clip_id == Some(clip.id);
                let fill_c = if !audible {
                    Color::from_rgba8(0x52, 0x52, 0x5B, 0.35)
                } else if selected {
                    Color::from_rgba8(0x10, 0xB9, 0x81, 0.50)
                } else {
                    Color::from_rgba8(0x10, 0xB9, 0x81, if any_solo { 0.30 } else { 0.28 })
                };
                b.fill_rectangle(Point::new(x0, ly + 2.0), Size::new(w, A_H - 4.0), Fill::from(fill_c));
            }
        });

        // Overlay layer (rendered strictly ABOVE all wgpu images / filmstrips!)
        overlay.with_clip(clip_rect, |ov| {
            // V1 borders, trim handles, labels & link badge
            for clip in &self.timeline.video_clips {
                let x0 = time_to_x(clip.timeline_start, total, track_w, self.zoom, self.scroll);
                let x1 = time_to_x(clip.timeline_end(), total, track_w, self.zoom, self.scroll);
                let w = (x1 - x0 - 1.5).max(4.0);
                let selected = self.selected_clip_id == Some(clip.id);
                let linked = self.timeline.is_clip_linked(clip.id);
                let r_clip = Rectangle::new(Point::new(x0, V1_Y + 2.0), Size::new(w, V1_H - 4.0));

                let border_c = if selected {
                    Color::from_rgb8(0x60, 0xA5, 0xFA)
                } else {
                    Color::from_rgb8(0x3B, 0x82, 0xF6)
                };
                ov.stroke(
                    &Path::rectangle(r_clip.position(), r_clip.size()),
                    Stroke::default()
                        .with_color(border_c)
                        .with_width(if selected { 2.0 } else { 1.0 }),
                );
                if selected && w >= 20.0 {
                    let hc = Color::from_rgb8(0xBF, 0xDB, 0xFE);
                    ov.fill_rectangle(Point::new(x0, V1_Y + 2.0), Size::new(4.5, V1_H - 4.0), hc);
                    ov.fill_rectangle(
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
                    let link_mark = if linked { " [L]" } else { "" };
                    let label = format!(
                        "{}{} · {}",
                        truncate_chars(src_name, 14),
                        link_mark,
                        format_timecode(clip.effective_duration())
                    );
                    // Subtle dark scrim strip behind label so it stays readable over bright frames
                    ov.with_clip(r_clip, |cov| {
                        cov.fill_rectangle(
                            Point::new(x0 + 2.0, V1_Y + V1_H - 20.0),
                            Size::new((w - 4.0).min(185.0), 16.0),
                            Color::from_rgba8(0, 0, 0, 0.58),
                        );
                        cov.fill_text(Text {
                            content: label,
                            position: Point::new(x0 + 6.0, V1_Y + V1_H - 18.0),
                            color: Color::WHITE,
                            size: 10.0.into(),
                            ..Text::default()
                        });
                    });
                }
            }

            // Audio clip borders, trim handles & labels
            for clip in &self.timeline.audio_clips {
                let ly = audio_lane_y(clip.track_idx);
                let x0 = time_to_x(clip.timeline_start, total, track_w, self.zoom, self.scroll);
                let x1 = time_to_x(clip.timeline_end(), total, track_w, self.zoom, self.scroll);
                let w = (x1 - x0 - 1.5).max(4.0);
                let selected = self.selected_clip_id == Some(clip.id);
                let linked = self.timeline.is_clip_linked(clip.id);
                let audible = self.timeline.is_audio_track_audible(clip.track_idx) && !clip.muted;
                let border_c = if selected {
                    Color::from_rgb8(0x6E, 0xE7, 0xB7)
                } else if audible {
                    Color::from_rgb8(0x10, 0xB9, 0x81)
                } else {
                    Color::from_rgb8(0x71, 0x71, 0x7A)
                };
                ov.stroke(
                    &Path::rectangle(Point::new(x0, ly + 2.0), Size::new(w, A_H - 4.0)),
                    Stroke::default()
                        .with_color(border_c)
                        .with_width(if selected { 2.0 } else { 1.0 }),
                );
                if selected && w >= 20.0 {
                    let hc = Color::from_rgb8(0xA7, 0xF3, 0xD0);
                    ov.fill_rectangle(Point::new(x0, ly + 2.0), Size::new(4.0, A_H - 4.0), hc);
                    ov.fill_rectangle(
                        Point::new(x0 + w - 4.0, ly + 2.0),
                        Size::new(4.0, A_H - 4.0),
                        hc,
                    );
                }
                if w > 30.0 {
                    let (src_name, stream_lbl) = self
                        .timeline
                        .sources
                        .get(clip.source_idx)
                        .map(|s| {
                            let sl = s
                                .audio_streams
                                .iter()
                                .find(|st| st.stream_index == clip.audio_stream_idx)
                                .map(|st| st.label.as_str())
                                .unwrap_or("A");
                            (s.name.as_str(), sl)
                        })
                        .unwrap_or(("audio", "A"));
                    let link_mark = if linked { " [L]" } else { "" };
                    let mute_mark = if !audible { " (M)" } else { "" };
                    let label = format!(
                        "{}: {}{}{}",
                        stream_lbl,
                        truncate_chars(src_name, 16),
                        link_mark,
                        mute_mark
                    );
                    let r_aud = Rectangle::new(Point::new(x0, ly + 2.0), Size::new(w, A_H - 4.0));
                    ov.with_clip(r_aud, |cov| {
                        cov.fill_text(Text {
                            content: label,
                            position: Point::new(x0 + 7.0, ly + A_H * 0.5 - 6.0),
                            color: if self.dark || !audible {
                                Color::WHITE
                            } else {
                                self.p.text
                            },
                            size: 10.0.into(),
                            ..Text::default()
                        });
                    });
                }
            }

            // Blade hover cut preview line
            if self.tool == TimelineTool::Blade {
                if let (Some(hx), Some(hy)) = (state.hover_x, state.hover_y) {
                    if hx >= LABEL_W && hy > RULER_H {
                        let cut_c = Color::from_rgb8(0xFB, 0xBF, 0x24);
                        ov.stroke(
                            &Path::line(Point::new(hx, RULER_H), Point::new(hx, bounds.height)),
                            Stroke::default().with_color(cut_c).with_width(1.5),
                        );
                    }
                }
            }

            // Crisp red PLAYHEAD + top pentagon marker (ALWAYS on top of thumbnails!)
            if total > 0.0 {
                let px = time_to_x(self.playhead, total, track_w, self.zoom, self.scroll);
                let red = Color::from_rgb8(0xEF, 0x44, 0x44);
                ov.stroke(
                    &Path::line(Point::new(px, 0.0), Point::new(px, bounds.height)),
                    Stroke::default().with_color(red).with_width(2.0),
                );
                let head = Path::new(|b| {
                    b.move_to(Point::new(px - 6.5, 0.0));
                    b.line_to(Point::new(px + 6.5, 0.0));
                    b.line_to(Point::new(px + 6.5, 7.0));
                    b.line_to(Point::new(px, 13.0));
                    b.line_to(Point::new(px - 6.5, 7.0));
                    b.close();
                });
                ov.fill(&head, Fill::from(red));
            }
        });

        vec![base.into_geometry(), overlay.into_geometry()]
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
    selected_clip_id: Option<u64>,
    tool: TimelineTool,
    zoom: f32,
    scroll: f32,
    p: theme::Palette,
    dark: bool,
    lang: Lang,
) -> Element<'a, TimelineEvent> {
    let n_tracks = timeline.visible_audio_track_count();
    let total_h = audio_lane_y(n_tracks) + 8.0;
    Canvas::new(TimelineProgram {
        timeline,
        filmstrips,
        playhead,
        selected_clip_id,
        tool,
        zoom,
        scroll,
        p,
        dark,
        lang,
    })
    .width(Length::Fill)
    .height(Length::Fixed(total_h))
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
        let edge = x_to_time(99999.0, 60.0, 300.0, f32::NAN, f32::NEG_INFINITY);
        assert!((edge - 60.0).abs() < 1e-4);
    }

    #[test]
    fn truncate_handles_vietnamese_utf8() {
        assert_eq!(truncate_chars("video_tiếng_việt_dài.mp4", 10), "video_tiến…");
    }
}
