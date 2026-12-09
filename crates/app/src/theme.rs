//! The look: light or dark, following the system unless the user chose, and
//! the colours that differ from the component kit's defaults.

use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::*;

use crate::net;

const SETTING_THEME: &str = "theme";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    System,
    Light,
    Dark,
}

impl Choice {
    pub const ALL: [Choice; 3] = [Choice::System, Choice::Light, Choice::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Choice::System => "Theme: same as system",
            Choice::Light => "Theme: light",
            Choice::Dark => "Theme: dark",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Choice::System => "system",
            Choice::Light => "light",
            Choice::Dark => "dark",
        }
    }
}

/// What the user chose; the system's appearance until they do.
pub fn choice() -> Choice {
    let saved = net::load_setting(SETTING_THEME);
    Choice::ALL.into_iter().find(|choice| Some(choice.key()) == saved.as_deref()).unwrap_or(Choice::System)
}

pub fn choose(choice: Choice, window: &mut Window, cx: &mut App) {
    net::save_setting(SETTING_THEME, Some(choice.key()));
    apply(window, cx);
}

/// Applies the chosen theme. Also called when the system's appearance changes.
pub fn apply(window: &mut Window, cx: &mut App) {
    let mode = match choice() {
        Choice::Light => ThemeMode::Light,
        Choice::Dark => ThemeMode::Dark,
        Choice::System => window.appearance().into(),
    };
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        // Changing the mode reloads the kit's theme, so everything of ours is set again.
        theme.font_family = "Inter".into();
        theme.mono_font_family = "JetBrains Mono".into();
        let blue = |lightness: f32| hsla(207. / 360., 0.84, lightness, 1.);
        theme.primary = blue(0.52);
        theme.primary_hover = blue(0.57);
        theme.primary_active = blue(0.47);
        theme.primary_foreground = gpui_kit::white();
        // Buttons keep their own copies of the primary colours.
        theme.button_primary = theme.primary;
        theme.button_primary_hover = theme.primary_hover;
        theme.button_primary_active = theme.primary_active;
        theme.button_primary_foreground = theme.primary_foreground;
        theme.ring = blue(0.52);
        theme.link = blue(if mode.is_dark() { 0.62 } else { 0.45 });
        let grey = |lightness: f32| hsla(0., 0., lightness, 1.);
        if mode.is_dark() {
            theme.background = grey(0.08);
            theme.sidebar = grey(0.075);
            theme.border = grey(0.16);
            theme.sidebar_border = grey(0.14);
            theme.muted = grey(0.12);
            theme.accent = grey(0.16);
            theme.sidebar_accent = grey(0.15);
            theme.popover = grey(0.11);
        } else {
            theme.sidebar = grey(0.975);
            theme.sidebar_accent = grey(0.92);
        }
    });
}

/// The surface of a card lying on the whiteboard.
pub fn card(cx: &App) -> Hsla {
    use gpui_kit::component::ActiveTheme as _;
    if cx.theme().mode.is_dark() { hsla(0., 0., 0.145, 1.) } else { gpui_kit::white() }
}

/// The whiteboard's own background.
pub fn canvas(cx: &App) -> Hsla {
    use gpui_kit::component::ActiveTheme as _;
    if cx.theme().mode.is_dark() { hsla(0., 0., 0.08, 1.) } else { hsla(0., 0., 0.965, 1.) }
}
