//! Formulas: LaTeX drawn into pictures that text and pages can carry.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::*;
use latex_rust::{Color, Dim, MathFont, MathStyle, SvgOptions};

/// A formula drawn at one size and colour, ready to paint.
#[derive(Clone)]
pub struct Formula {
    pub image: Arc<RenderImage>,
    pub size: Size<Pixels>,
    /// From the top of the picture down to the formula's baseline.
    pub baseline: Pixels,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    source: String,
    display: bool,
    color: u32,
    /// Font size and scale, in hundredths.
    size: u32,
    scale: u32,
}

/// Formulas drawn lately, with when each was last asked for.
#[derive(Default)]
struct Cache {
    drawn: HashMap<Key, (u64, Result<Formula, String>)>,
    clock: u64,
}

/// How many drawn formulas are kept before the least used are let go.
const KEPT: usize = 400;

thread_local! {
    static FONT: Option<MathFont> = MathFont::stix_two_math().map_err(|error| log::error!("math font: {error}")).ok();
    static CACHE: RefCell<Cache> = RefCell::default();
}

/// `source` drawn in `color` at `font_size`, `display` for a formula on a
/// line of its own; or why it cannot be.
pub fn formula(
    source: &str,
    display: bool,
    color: Hsla,
    font_size: Pixels,
    window: &mut Window,
    cx: &mut App,
) -> Result<Formula, String> {
    let scale = window.scale_factor();
    let rgba = Rgba::from(color);
    let channel = |value: f32| (value.clamp(0., 1.) * 255.).round() as u8;
    let (r, g, b) = (channel(rgba.r), channel(rgba.g), channel(rgba.b));
    let key = Key {
        source: source.to_owned(),
        display,
        color: u32::from_be_bytes([r, g, b, 0]),
        size: (f32::from(font_size) * 100.).round() as u32,
        scale: (scale * 100.).round() as u32,
    };
    let found = CACHE.with_borrow_mut(|cache| {
        cache.clock += 1;
        let clock = cache.clock;
        cache.drawn.get_mut(&key).map(|(used, drawn)| {
            *used = clock;
            drawn.clone()
        })
    });
    if let Some(drawn) = found {
        return drawn;
    }
    let drawn = draw(source, display, Color::rgb(r, g, b), f32::from(font_size)).and_then(|svg| {
        let image = cx.svg_renderer().render_single_frame(svg.svg.as_bytes(), scale).map_err(|error| error.to_string())?;
        Ok(Formula { image, size: size(px(svg.width), px(svg.height)), baseline: px(svg.baseline) })
    });
    let evicted = CACHE.with_borrow_mut(|cache| {
        let clock = cache.clock;
        cache.drawn.insert(key, (clock, drawn.clone()));
        if cache.drawn.len() <= KEPT {
            return Vec::new();
        }
        let mut ages: Vec<u64> = cache.drawn.values().map(|(used, _)| *used).collect();
        ages.sort_unstable();
        let cutoff = ages[ages.len() - KEPT * 3 / 4];
        let mut evicted = Vec::new();
        cache.drawn.retain(|_, (used, drawn)| {
            if *used >= cutoff {
                return true;
            }
            if let Ok(formula) = drawn {
                evicted.push(formula.image.clone());
            }
            false
        });
        evicted
    });
    for image in evicted {
        cx.drop_image(image, Some(window));
    }
    drawn
}

struct Svg {
    svg: String,
    width: f32,
    height: f32,
    baseline: f32,
}

/// The formula as SVG whose units are pixels.
fn draw(source: &str, display: bool, color: Color, font_size: f32) -> Result<Svg, String> {
    if source.trim().is_empty() {
        return Err("The formula is empty".to_owned());
    }
    FONT.with(|font| {
        let font = font.as_ref().ok_or("The math font could not be read")?;
        let options = SvgOptions {
            font_size_pt: Dim::ratio((font_size * 100.).round() as i64, 100),
            color,
            display,
        };
        let tree = latex_rust::parse(source).map_err(|error| error.to_string())?;
        let style = if display { MathStyle::Display } else { MathStyle::Text };
        let tree = latex_rust::layout_with_em_size_pt(&tree, font, style, &options.font_size_pt)
            .map_err(|error| error.to_string())?;
        let image = latex_rust::render_svg_with_metrics(&tree, font, &options).map_err(|error| error.to_string())?;
        let number = |dim: &Dim| dim.to_dec_string().parse::<f32>().unwrap_or(0.);
        // The SVG is sized in points; here one unit is one pixel.
        let mut svg = image.svg;
        if let Some(open) = svg.find("<svg")
            && let Some(close) = svg[open..].find('>').map(|at| open + at)
        {
            let head = svg[open..close].replace("pt\"", "\"");
            svg.replace_range(open..close, &head);
        }
        Ok(Svg { svg, width: number(&image.width_pt), height: number(&image.height_pt), baseline: number(&image.baseline_pt) })
    })
}

/// A formula on a line of its own, centred; or what is wrong with it.
#[derive(IntoElement)]
pub struct MathBlock {
    source: SharedString,
}

impl MathBlock {
    pub fn new(source: impl Into<SharedString>) -> Self {
        Self { source: source.into() }
    }
}

impl RenderOnce for MathBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        use gpui_kit::component::ActiveTheme as _;
        let theme = cx.theme().clone();
        let font_size = rems(1.125).to_pixels(window.rem_size());
        let row = div().flex().flex_row().items_center().w_full().justify_center().py(rems(0.375)).overflow_x_hidden();
        match formula(&self.source, true, theme.foreground, font_size, window, cx) {
            Ok(formula) => row.child(
                img(ImageSource::Render(formula.image))
                    .flex_shrink_0()
                    .w(formula.size.width)
                    .h(formula.size.height),
            ),
            Err(error) => row.child(
                div()
                    .text_size(rems(0.8125))
                    .text_color(if self.source.trim().is_empty() { theme.muted_foreground } else { theme.red })
                    .child(if self.source.trim().is_empty() { "Empty formula".to_owned() } else { error }),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Color, draw};

    #[test]
    fn latex_is_drawn_or_explained() {
        let svg = draw(r"\frac{a}{b} + x^2", false, Color::rgb(0, 0, 0), 16.).expect("drawn");
        let head = &svg.svg[..svg.svg.find("<svg").unwrap() + 200];
        assert!(!head.contains("pt\""), "{head}");
        assert!(svg.width > 30. && svg.height > 16. && svg.baseline > 0. && svg.baseline < svg.height);
        assert!(draw(r"\frac{a", false, Color::rgb(0, 0, 0), 16.).is_err());
        assert!(draw("  ", false, Color::rgb(0, 0, 0), 16.).is_err());
    }
}
