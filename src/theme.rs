use iced::overlay::menu;
use iced::widget::{
    button, checkbox, container, pick_list, progress_bar, scrollable, slider, text_editor,
    text_input,
};
use iced::{Background, Border, Color, Shadow, Theme};

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Color,
    pub sidebar: Color,
    pub card: Color,
    pub hover: Color,
    pub input_bg: Color,
    pub border: Color,
    pub border_strong: Color,
    pub text: Color,
    pub muted: Color,
    pub primary_bg: Color,
    pub primary_fg: Color,
    pub primary_hover: Color,
    pub success: Color,
    pub badge_bg: Color,
    pub error_bg: Color,
    pub error_fg: Color,
    pub error_border: Color,
    pub track: Color,
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: Color::from_rgb8(0x0A, 0x0A, 0x0A),
            sidebar: Color::from_rgb8(0x0E, 0x0E, 0x0E),
            card: Color::from_rgb8(0x14, 0x14, 0x14),
            hover: Color::from_rgb8(0x1D, 0x1D, 0x1D),
            input_bg: Color::from_rgb8(0x11, 0x11, 0x11),
            border: Color::from_rgb8(0x26, 0x26, 0x26),
            border_strong: Color::from_rgb8(0x6E, 0x6E, 0x78),
            text: Color::from_rgb8(0xF4, 0xF4, 0xF5),
            muted: Color::from_rgb8(0x8A, 0x8A, 0x93),
            primary_bg: Color::from_rgb8(0xF4, 0xF4, 0xF5),
            primary_fg: Color::from_rgb8(0x0A, 0x0A, 0x0A),
            primary_hover: Color::from_rgb8(0xDC, 0xDC, 0xE0),
            success: Color::from_rgb8(0x4A, 0xDE, 0x80),
            badge_bg: Color::from_rgb8(0x22, 0x22, 0x25),
            error_bg: Color::from_rgb8(0x1E, 0x14, 0x14),
            error_fg: Color::from_rgb8(0xE5, 0x73, 0x73),
            error_border: Color::from_rgb8(0x4A, 0x25, 0x25),
            track: Color::from_rgb8(0x26, 0x26, 0x26),
        }
    } else {
        Palette {
            bg: Color::from_rgb8(0xF5, 0xF5, 0xF7),
            sidebar: Color::from_rgb8(0xEF, 0xEF, 0xF2),
            card: Color::from_rgb8(0xFF, 0xFF, 0xFF),
            hover: Color::from_rgb8(0xE6, 0xE6, 0xEB),
            input_bg: Color::from_rgb8(0xFA, 0xFA, 0xFB),
            border: Color::from_rgb8(0xDC, 0xDC, 0xE2),
            border_strong: Color::from_rgb8(0x70, 0x70, 0x7A),
            text: Color::from_rgb8(0x11, 0x11, 0x11),
            muted: Color::from_rgb8(0x52, 0x52, 0x5B),
            primary_bg: Color::from_rgb8(0x11, 0x11, 0x11),
            primary_fg: Color::from_rgb8(0xFF, 0xFF, 0xFF),
            primary_hover: Color::from_rgb8(0x2A, 0x2A, 0x2E),
            success: Color::from_rgb8(0x15, 0x80, 0x3D),
            badge_bg: Color::from_rgb8(0xE8, 0xE8, 0xEC),
            error_bg: Color::from_rgb8(0xFD, 0xF2, 0xF2),
            error_fg: Color::from_rgb8(0xB4, 0x23, 0x18),
            error_border: Color::from_rgb8(0xF2, 0xC6, 0xC2),
            track: Color::from_rgb8(0xE0, 0xE0, 0xE5),
        }
    }
}

pub fn iced_theme(dark: bool) -> Theme {
    let p = palette(dark);
    Theme::custom(
        if dark { "Hustfy Dark" } else { "Hustfy Light" }.to_string(),
        iced::theme::Palette {
            background: p.bg,
            text: p.text,
            primary: p.primary_bg,
            success: p.success,
            warning: p.muted,
            danger: p.error_fg,
        },
    )
}

pub fn sidebar_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.sidebar)),
        border: Border {
            color: p.border,
            width: 0.0,
            radius: 0.0.into(),
        },
        ..Default::default()
    }
}

pub fn content_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.bg)),
        ..Default::default()
    }
}

pub fn divider_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.border)),
        ..Default::default()
    }
}

pub fn card_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.card)),
        border: Border {
            color: p.border,
            width: 1.0,
            radius: 8.0.into(),
        },
        shadow: Shadow::default(),
        ..Default::default()
    }
}

pub fn dropzone_style(p: Palette, active: bool) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(if active { p.hover } else { p.card })),
        border: Border {
            color: if active { p.primary_bg } else { p.border_strong },
            width: if active { 1.5 } else { 1.0 },
            radius: 10.0.into(),
        },
        ..Default::default()
    }
}

pub fn pill_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.badge_bg)),
        border: Border {
            color: p.border,
            width: 1.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

pub fn error_box_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.error_bg)),
        border: Border {
            color: p.error_border,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

pub fn tooltip_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.card)),
        border: Border {
            color: p.border_strong,
            width: 1.0,
            radius: 6.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.16),
            offset: iced::Vector::new(0.0, 3.0),
            blur_radius: 10.0,
        },
        ..Default::default()
    }
}

pub fn nav_btn_style(p: Palette, active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let bg = if active {
            Some(Background::Color(p.hover))
        } else if hovered {
            Some(Background::Color(p.card))
        } else {
            None
        };
        button::Style {
            background: bg,
            text_color: if active || hovered { p.text } else { p.muted },
            border: Border {
                color: if active {
                    p.border_strong
                } else if hovered {
                    p.border
                } else {
                    Color::TRANSPARENT
                },
                width: if active || hovered { 1.0 } else { 0.0 },
                radius: 7.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn primary_btn_style(p: Palette) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let (bg, fg, border_col) = match status {
            button::Status::Disabled => (
                Color { a: 0.72, ..p.badge_bg },
                Color { a: 0.72, ..p.muted },
                Color { a: 0.55, ..p.border },
            ),
            button::Status::Pressed => (p.muted, p.primary_fg, Color::TRANSPARENT),
            button::Status::Hovered => (p.primary_hover, p.primary_fg, Color::TRANSPARENT),
            button::Status::Active => (p.primary_bg, p.primary_fg, Color::TRANSPARENT),
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_col,
                width: if matches!(status, button::Status::Disabled) { 1.0 } else { 0.0 },
                radius: 7.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn secondary_btn_style(p: Palette) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Disabled => Color { a: 0.65, ..p.card },
            button::Status::Pressed => p.badge_bg,
            button::Status::Hovered => p.hover,
            _ => p.card,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: match status {
                button::Status::Disabled => Color { a: 0.68, ..p.muted },
                _ => p.text,
            },
            border: Border {
                color: match status {
                    button::Status::Disabled => Color { a: 0.55, ..p.border },
                    button::Status::Hovered | button::Status::Pressed => p.border_strong,
                    _ => p.border,
                },
                width: 1.0,
                radius: 7.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn danger_btn_style(p: Palette) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Disabled => Color { a: 0.55, ..p.card },
            button::Status::Pressed | button::Status::Hovered => p.error_bg,
            _ => p.card,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: match status {
                button::Status::Disabled => Color { a: 0.52, ..p.error_fg },
                _ => p.error_fg,
            },
            border: Border {
                color: match status {
                    button::Status::Disabled => Color { a: 0.45, ..p.border },
                    button::Status::Hovered | button::Status::Pressed => p.error_fg,
                    _ => p.error_border,
                },
                width: 1.0,
                radius: 7.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn ghost_btn_style(p: Palette) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| button::Style {
        background: match status {
            button::Status::Hovered | button::Status::Pressed => Some(Background::Color(p.hover)),
            _ => None,
        },
        text_color: match status {
            button::Status::Disabled => Color { a: 0.60, ..p.muted },
            button::Status::Hovered | button::Status::Pressed => p.text,
            _ => p.muted,
        },
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

pub fn filter_btn_style(p: Palette, active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let disabled = matches!(status, button::Status::Disabled);
        button::Style {
            background: Some(Background::Color(if active {
                if disabled {
                    Color { a: 0.65, ..p.primary_bg }
                } else if hovered {
                    p.primary_hover
                } else {
                    p.primary_bg
                }
            } else if hovered {
                p.hover
            } else {
                p.card
            })),
            text_color: if active {
                p.primary_fg
            } else if disabled {
                Color { a: 0.60, ..p.muted }
            } else if hovered {
                p.text
            } else {
                p.muted
            },
            border: Border {
                color: if active {
                    p.primary_bg
                } else if hovered {
                    p.border_strong
                } else {
                    p.border
                },
                width: 1.0,
                radius: 6.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn text_editor_style(p: Palette) -> impl Fn(&Theme, text_editor::Status) -> text_editor::Style {
    move |_, status| {
        let focused = matches!(status, text_editor::Status::Focused { .. });
        text_editor::Style {
            background: Background::Color(p.input_bg),
            border: Border {
                color: if focused { p.border_strong } else { p.border },
                width: if focused { 1.5 } else { 1.0 },
                radius: 7.0.into(),
            },
            placeholder: p.muted,
            value: p.text,
            selection: Color::from_rgba(p.text.r, p.text.g, p.text.b, 0.2),
        }
    }
}

pub fn input_style(p: Palette) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
    move |_, status| {
        let focused = matches!(status, text_input::Status::Focused { .. });
        text_input::Style {
            background: Background::Color(p.input_bg),
            border: Border {
                color: if focused { p.border_strong } else { p.border },
                width: if focused { 1.5 } else { 1.0 },
                radius: 7.0.into(),
            },
            icon: p.muted,
            placeholder: p.muted,
            value: p.text,
            selection: Color::from_rgba(p.text.r, p.text.g, p.text.b, 0.2),
        }
    }
}

pub fn pick_style(p: Palette) -> impl Fn(&Theme, pick_list::Status) -> pick_list::Style {
    move |_, status| {
        let active = matches!(status, pick_list::Status::Opened { .. } | pick_list::Status::Hovered);
        pick_list::Style {
            text_color: p.text,
            placeholder_color: p.muted,
            handle_color: p.muted,
            background: Background::Color(match status {
                pick_list::Status::Hovered => p.hover,
                _ => p.input_bg,
            }),
            border: Border {
                color: if active { p.border_strong } else { p.border },
                width: if matches!(status, pick_list::Status::Opened { .. }) { 1.5 } else { 1.0 },
                radius: 7.0.into(),
            },
        }
    }
}

pub fn menu_style(p: Palette) -> impl Fn(&Theme) -> menu::Style {
    move |_| menu::Style {
        background: Background::Color(p.card),
        border: Border {
            color: p.border_strong,
            width: 1.0,
            radius: 7.0.into(),
        },
        text_color: p.text,
        selected_text_color: p.primary_fg,
        selected_background: Background::Color(p.primary_bg),
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.16),
            offset: iced::Vector::new(0.0, 4.0),
            blur_radius: 12.0,
        },
    }
}

pub fn progress_style(p: Palette) -> impl Fn(&Theme) -> progress_bar::Style {
    move |_| progress_bar::Style {
        background: Background::Color(p.track),
        bar: Background::Color(p.text),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        },
    }
}

pub fn progress_color_style(p: Palette, bar_color: Color) -> impl Fn(&Theme) -> progress_bar::Style {
    move |_| progress_bar::Style {
        background: Background::Color(p.track),
        bar: Background::Color(bar_color),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        },
    }
}

pub fn scroll_style(p: Palette) -> impl Fn(&Theme, scrollable::Status) -> scrollable::Style {
    move |_, status| {
        let scroller_color = match status {
            scrollable::Status::Hovered { .. } | scrollable::Status::Dragged { .. } => {
                p.border_strong
            }
            _ => p.border,
        };
        let rail = scrollable::Rail {
            background: None,
            border: Border::default(),
            scroller: scrollable::Scroller {
                background: Background::Color(scroller_color),
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: 4.0.into(),
                },
            },
        };
        scrollable::Style {
            container: container::Style::default(),
            vertical_rail: rail,
            horizontal_rail: rail,
            gap: None,
            auto_scroll: scrollable::AutoScroll {
                background: Background::Color(p.card),
                border: Border {
                    color: p.border,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                shadow: Shadow::default(),
                icon: p.muted,
            },
        }
    }
}

pub fn slider_style(p: Palette) -> impl Fn(&Theme, slider::Status) -> slider::Style {
    move |_, status| {
        let active = matches!(status, slider::Status::Hovered | slider::Status::Dragged);
        slider::Style {
            rail: slider::Rail {
                backgrounds: (Background::Color(p.text), Background::Color(p.track)),
                width: 4.0,
                border: Border {
                    radius: 999.0.into(),
                    width: 0.0,
                    color: Color::TRANSPARENT,
                },
            },
            handle: slider::Handle {
                shape: slider::HandleShape::Circle { radius: 7.0 },
                background: Background::Color(if active { p.primary_hover } else { p.primary_bg }),
                border_width: 1.5,
                border_color: p.border_strong,
            },
        }
    }
}

pub fn checkbox_style(p: Palette) -> impl Fn(&Theme, checkbox::Status) -> checkbox::Style {
    move |_, status| {
        let is_checked = matches!(
            status,
            checkbox::Status::Active { is_checked: true }
                | checkbox::Status::Hovered { is_checked: true }
                | checkbox::Status::Disabled { is_checked: true }
        );
        let disabled = matches!(status, checkbox::Status::Disabled { .. });
        let hovered = matches!(status, checkbox::Status::Hovered { .. });
        checkbox::Style {
            background: Background::Color(if is_checked {
                if disabled {
                    Color { a: 0.45, ..p.primary_bg }
                } else {
                    p.primary_bg
                }
            } else if disabled {
                Color { a: 0.55, ..p.input_bg }
            } else {
                p.input_bg
            }),
            icon_color: p.primary_fg,
            border: Border {
                color: if disabled {
                    Color { a: 0.45, ..p.border_strong }
                } else if is_checked || hovered {
                    p.text
                } else {
                    p.border_strong
                },
                width: if hovered && !disabled { 1.5 } else { 1.0 },
                radius: 4.0.into(),
            },
            text_color: Some(if disabled {
                Color { a: 0.55, ..p.muted }
            } else {
                p.text
            }),
        }
    }
}

pub fn hidden_scroll_dir() -> scrollable::Direction {
    scrollable::Direction::Vertical(scrollable::Scrollbar::hidden())
}

pub fn tile_btn_style(p: Palette) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Pressed => p.badge_bg,
            button::Status::Hovered => p.hover,
            _ => p.card,
        };
        let border_col = if matches!(status, button::Status::Hovered | button::Status::Pressed) {
            p.border_strong
        } else {
            p.border
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: p.text,
            border: Border {
                color: border_col,
                width: 1.0,
                radius: 12.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn tile_icon_box_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.badge_bg)),
        border: Border {
            color: p.border,
            width: 1.0,
            radius: 14.0.into(),
        },
        ..Default::default()
    }
}

pub fn gallery_badge_style() -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.74))),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 999.0.into(),
        },
        ..Default::default()
    }
}

pub fn gallery_thumb_bg_style(p: Palette) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(p.input_bg)),
        border: Border {
            color: p.border,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

pub fn modal_scrim_style() -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.52))),
        ..Default::default()
    }
}
