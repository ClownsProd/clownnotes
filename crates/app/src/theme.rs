//! The look: light or dark, following the system unless the user chose, and
//! the colours that differ from the component kit's defaults.

use gpui_kit::component::ActiveTheme as _;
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

    /// The choice on its own, as the theme button's tooltip names the next one.
    pub fn name(self) -> &'static str {
        match self {
            Choice::System => "same as system",
            Choice::Light => "light",
            Choice::Dark => "dark",
        }
    }

    /// The theme button's icon.
    pub fn icon(self) -> gpui_kit::assets::IconName {
        use gpui_kit::assets::IconName;
        match self {
            Choice::System => IconName::SunMoon,
            Choice::Light => IconName::Sun,
            Choice::Dark => IconName::Moon,
        }
    }

    /// What the theme button turns it into.
    pub fn next(self) -> Choice {
        match self {
            Choice::System => Choice::Light,
            Choice::Light => Choice::Dark,
            Choice::Dark => Choice::System,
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

/// Hues told apart from each other and from the page in either theme.
const PEOPLE: [f32; 8] = [0., 24., 140., 178., 205., 240., 275., 325.];

/// The colour a person has everywhere, for their caret and their name.
pub fn person(id: &str, cx: &App) -> Hsla {
    let hash = id.bytes().fold(0x811c_9dc5_u32, |hash, byte| (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193));
    let hue = PEOPLE[hash as usize % PEOPLE.len()];
    hsla(hue / 360., 0.75, if cx.theme().mode.is_dark() { 0.62 } else { 0.46 }, 1.)
}

/// A person's colour, dark enough for white text on it.
pub fn person_back(color: Hsla) -> Hsla {
    Hsla { l: 0.42, ..color }
}

/// The ground of commented text; it lets the text and page show through.
pub fn commented(strong: bool) -> Hsla {
    hsla(45. / 360., 0.95, 0.5, if strong { 0.42 } else { 0.2 })
}

/// Hue and saturation of each colour of [`crate::rich::model::TINTS`].
const TINT_HUES: [(f32, f32); 8] =
    [(0., 0.72), (25., 0.85), (45., 0.9), (140., 0.55), (175., 0.6), (212., 0.75), (270., 0.55), (220., 0.08)];

/// Text in a colour of [`crate::rich::model::TINTS`] (counting from 1), readable
/// on the page in either theme.
pub fn tint_text(ix: u8, cx: &App) -> Hsla {
    let Some((hue, saturation)) = TINT_HUES.get((ix as usize).wrapping_sub(1)) else { return cx.theme().foreground };
    let dark = cx.theme().mode.is_dark();
    // Yellow and orange need to be darker to be read on white.
    let light = match (dark, ix) {
        (true, _) => 0.7,
        (false, 2 | 3) => 0.4,
        (false, _) => 0.46,
    };
    hsla(hue / 360., *saturation, light, 1.)
}

/// The highlight behind text, in a colour of [`crate::rich::model::TINTS`].
pub fn tint_back(ix: u8, cx: &App) -> Hsla {
    let Some((hue, saturation)) = TINT_HUES.get((ix as usize).wrapping_sub(1)) else { return hsla(0., 0., 0., 0.) };
    if cx.theme().mode.is_dark() {
        hsla(hue / 360., saturation * 0.7, 0.3, 0.85)
    } else {
        hsla(hue / 360., (saturation * 1.1).min(1.), 0.86, 1.)
    }
}

/// The surface of a card lying on the whiteboard.
pub fn card(cx: &App) -> Hsla {
    if cx.theme().mode.is_dark() { hsla(0., 0., 0.145, 1.) } else { gpui_kit::white() }
}

/// The whiteboard's own background.
pub fn canvas(cx: &App) -> Hsla {
    if cx.theme().mode.is_dark() { hsla(0., 0., 0.08, 1.) } else { hsla(0., 0., 0.965, 1.) }
}
