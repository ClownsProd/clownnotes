//! The element that lays out and paints one block's text, with its caret
//! and selection when it is being edited.

use std::ops::Range;
use std::rc::Rc;

use gpui_kit::*;

use super::editor::RichEditor;
use super::math::{self, Formula};
use crate::theme;

/// Something shown in place of what the text says: the name a mentioned
/// person goes by now, or a formula drawn instead of its LaTeX. For that the
/// text shows a stretch of invisible dots as wide as the picture, painted
/// over them.
#[derive(Clone)]
pub struct Swap {
    /// Where it is in the text.
    source: Range<usize>,
    /// Where the name or the dots are in the text as shown.
    shown: Range<usize>,
    formula: Option<Formula>,
}

/// The dot that holds a formula's place: narrow, and never a place to wrap.
const DOT: char = '.';

/// A block's text, shaped and wrapped: one entry per line of the text,
/// each of which may wrap onto several rows.
pub struct TextLayout {
    lines: Vec<(usize, WrappedLine)>,
    pub line_height: Pixels,
    /// The length of the text and of the text as shown.
    len: usize,
    shown_len: usize,
    swaps: Vec<Swap>,
}

impl TextLayout {
    pub fn shape(
        text: &SharedString,
        runs: &[TextRun],
        font_size: Pixels,
        line_height: Pixels,
        width: Option<Pixels>,
        window: &mut Window,
    ) -> Self {
        Self::shape_swapped(text, runs, Vec::new(), text.len(), font_size, line_height, width, window)
    }

    /// Shapes `text`, a text of `len` bytes with `swaps` made in it.
    #[allow(clippy::too_many_arguments)]
    fn shape_swapped(
        text: &SharedString,
        runs: &[TextRun],
        swaps: Vec<Swap>,
        len: usize,
        font_size: Pixels,
        line_height: Pixels,
        width: Option<Pixels>,
        window: &mut Window,
    ) -> Self {
        let shaped = window.text_system().shape_text(text.clone(), font_size, runs, width, None).unwrap_or_default();
        let mut lines = Vec::with_capacity(shaped.len());
        let mut start = 0;
        for line in shaped {
            let len = line.len();
            lines.push((start, line));
            start += len + 1;
        }
        Self { lines, line_height, len, shown_len: text.len(), swaps }
    }

    /// Where `offset` in the text is in the text as shown.
    fn to_shown(&self, offset: usize) -> usize {
        let mut shown = offset;
        for swap in &self.swaps {
            if offset <= swap.source.start {
                break;
            }
            if offset < swap.source.end {
                return swap.shown.start;
            }
            shown = offset - swap.source.end + swap.shown.end;
        }
        shown
    }

    /// Where `shown` in the text as shown is in the text: a place on a
    /// formula goes to the nearer of its ends.
    fn to_source(&self, shown: usize) -> usize {
        let mut offset = shown;
        for swap in &self.swaps {
            if shown <= swap.shown.start {
                break;
            }
            if shown < swap.shown.end {
                let nearer_start = shown - swap.shown.start <= swap.shown.len() / 2;
                return if nearer_start { swap.source.start } else { swap.source.end };
            }
            offset = shown - swap.shown.end + swap.source.end;
        }
        offset
    }

    fn rows(line: &WrappedLine) -> usize {
        line.wrap_boundaries.len() + 1
    }

    pub fn height(&self) -> Pixels {
        let rows: usize = self.lines.iter().map(|(_, line)| Self::rows(line)).sum();
        self.line_height * rows.max(1) as f32
    }

    pub fn width(&self) -> Pixels {
        self.lines.iter().map(|(_, line)| line.unwrapped_layout.width).fold(px(0.), |a, b| a.max(b))
    }

    /// Where the caret for `offset` goes: the top left of its row.
    pub fn position(&self, offset: usize) -> Point<Pixels> {
        self.shown_position(self.to_shown(offset.min(self.len)))
    }

    fn shown_position(&self, offset: usize) -> Point<Pixels> {
        let offset = offset.min(self.shown_len);
        let mut top = px(0.);
        for (i, (start, line)) in self.lines.iter().enumerate() {
            let end = start + line.len();
            let last = i + 1 == self.lines.len();
            if offset <= end || last {
                let local = (offset.saturating_sub(*start)).min(line.len());
                let at = line.position_for_index(local, self.line_height).unwrap_or_default();
                return point(at.x, top + at.y);
            }
            top += self.line_height * Self::rows(line) as f32;
        }
        point(px(0.), px(0.))
    }

    /// The offset closest to `position`, relative to the text's top left.
    pub fn index_for(&self, position: Point<Pixels>) -> usize {
        let mut top = px(0.);
        for (i, (start, line)) in self.lines.iter().enumerate() {
            let height = self.line_height * Self::rows(line) as f32;
            let last = i + 1 == self.lines.len();
            if position.y < top + height || last {
                let local = point(position.x.max(px(0.)), (position.y - top).max(px(0.)).min(height - px(1.)));
                let index = match line.closest_index_for_position(local, self.line_height) {
                    Ok(index) | Err(index) => index,
                };
                return self.to_source(start + index.min(line.len())).min(self.len);
            }
            top += height;
        }
        0
    }

    fn paint(&self, origin: Point<Pixels>, window: &mut Window, cx: &mut App) {
        let mut top = px(0.);
        for (_, line) in &self.lines {
            let at = point(origin.x, origin.y + top);
            let _ = line.paint_background(at, self.line_height, TextAlign::Left, None, window, cx);
            let _ = line.paint(at, self.line_height, TextAlign::Left, None, window, cx);
            top += self.line_height * Self::rows(line) as f32;
        }
        for swap in &self.swaps {
            let start = self.shown_position(swap.shown.start);
            let end = self.shown_position(swap.shown.end);
            let Some(formula) = &swap.formula else { continue };
            // Centred on its dots, its baseline on the text's.
            let x = if end.y == start.y { (start.x + end.x - formula.size.width) / 2. } else { start.x };
            let (ascent, descent) = self
                .lines
                .iter()
                .find(|(line_start, line)| swap.shown.start <= line_start + line.len())
                .map_or((self.line_height * 0.75, self.line_height * 0.25), |(_, line)| {
                    (line.unwrapped_layout.ascent, line.unwrapped_layout.descent)
                });
            let baseline = start.y + (self.line_height - ascent - descent) / 2. + ascent;
            let bounds = Bounds::new(point(origin.x + x, origin.y + baseline - formula.baseline), formula.size);
            let _ = window.paint_image(bounds, bounds, Corners::default(), formula.image.clone(), 0, false);
        }
    }

    /// How far the text of each row reaches.
    fn row_widths(&self) -> Vec<Pixels> {
        let mut widths = Vec::new();
        for (_, line) in &self.lines {
            let layout = &line.unwrapped_layout;
            let mut start = px(0.);
            for wrap in &line.wrap_boundaries {
                let glyph = layout.runs.get(wrap.run_ix).and_then(|run| run.glyphs.get(wrap.glyph_ix));
                let end = glyph.map_or(layout.width, |glyph| glyph.position.x);
                widths.push(end - start);
                start = end;
            }
            widths.push(layout.width - start);
        }
        widths
    }

    /// Rectangles covering `range`, one per row it touches.
    pub fn selection_rects(&self, range: Range<usize>, origin: Point<Pixels>) -> Vec<Bounds<Pixels>> {
        let mut rects = Vec::new();
        if range.is_empty() {
            return rects;
        }
        let start = self.position(range.start);
        let end = self.position(range.end);
        let lh = self.line_height;
        let row = |y: Pixels| (y / lh).round() as usize;
        if start.y == end.y {
            rects.push(Bounds::from_corners(
                point(origin.x + start.x, origin.y + start.y),
                point(origin.x + end.x.max(start.x + px(4.)), origin.y + start.y + lh),
            ));
            return rects;
        }
        // Every row to where its text ends, and a little more for the break.
        let (first, last) = (row(start.y), row(end.y));
        for (ix, width) in self.row_widths().into_iter().enumerate().take(last).skip(first) {
            let y = origin.y + lh * ix as f32;
            let from = if ix == first { start.x } else { px(0.) };
            rects.push(Bounds::from_corners(
                point(origin.x + from, y),
                point(origin.x + width.max(from + px(6.)), y + lh),
            ));
        }
        rects.push(Bounds::from_corners(
            point(origin.x, origin.y + end.y),
            point(origin.x + end.x.max(px(6.)), origin.y + end.y + lh),
        ));
        rects
    }
}

/// What an element being edited needs to draw its caret and selection and
/// to take text input.
pub struct EditState {
    pub editor: Entity<RichEditor>,
    pub block_id: u64,
    pub caret: Option<usize>,
    pub selection: Option<Range<usize>>,
    pub takes_input: bool,
    pub caret_color: Hsla,
    pub selection_color: Hsla,
    /// The others writing here.
    pub peers: Vec<PeerMark>,
    /// Parts shown on a coloured ground.
    pub marks: Vec<(Range<usize>, Hsla)>,
}

/// What someone else has in a block: a caret, a part selected, or both.
pub struct PeerMark {
    pub name: SharedString,
    pub color: Hsla,
    /// Whether their name shows without pointing at their caret.
    pub named: bool,
    pub caret: Option<usize>,
    pub selection: Option<Range<usize>>,
}

impl PeerMark {
    /// Draws their caret in the row whose top left it is at, and their name.
    fn paint_caret(&self, at: Point<Pixels>, row: Pixels, window: &mut Window, cx: &mut App) {
        let caret = Bounds::new(point(at.x - px(1.), at.y + row * 0.08), size(px(2.), row * 0.84));
        window.paint_quad(fill(caret, self.color));
        let near = Bounds::new(point(at.x - px(6.), at.y), size(px(12.), row));
        let pointed = near.contains(&window.mouse_position());
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
            if phase == DispatchPhase::Bubble && near.contains(&event.position) != pointed {
                window.refresh();
            }
        });
        if !self.named && !pointed {
            return;
        }
        const HEIGHT: Pixels = px(16.);
        let run = TextRun {
            len: self.name.len(),
            font: window.text_style().font(),
            color: gpui_kit::white(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let name = window.text_system().shape_line(self.name.clone(), px(11.), &[run], None);
        let width = name.width() + px(8.);
        // Kept inside what can be seen at the right.
        let x = (at.x - px(1.)).min(window.content_mask().bounds.right() - width);
        let label = Bounds::new(point(x, caret.top() - HEIGHT), size(width, HEIGHT));
        window.paint_quad(fill(label, theme::person_back(self.color)).corner_radii(px(3.)));
        let _ = name.paint(point(x + px(4.), label.top()), HEIGHT, TextAlign::Left, None, window, cx);
    }
}

pub struct BlockText {
    text: SharedString,
    runs: Vec<TextRun>,
    font_size: Rems,
    line_height: Rems,
    placeholder: Option<(SharedString, TextRun)>,
    edit: Option<EditState>,
    math: Option<InlineMath>,
    /// People's present names, for where the text has older ones.
    names: Vec<(Range<usize>, SharedString)>,
    /// The text as shown, with its formulas drawn, once laid out.
    swapped: Option<(SharedString, Vec<TextRun>, Vec<Swap>)>,
}

/// The formulas in a block's text.
pub struct InlineMath {
    /// Where each formula's LaTeX is, and whether it is drawn rather than
    /// shown as LaTeX.
    pub formulas: Vec<(Range<usize>, bool)>,
    pub color: Hsla,
    /// For LaTeX that cannot be drawn.
    pub error_color: Hsla,
    /// The background LaTeX is shown on, which a drawn formula goes without.
    pub source_background: Hsla,
}

impl BlockText {
    pub fn new(text: SharedString, runs: Vec<TextRun>, font_size: Rems, line_height: Rems) -> Self {
        Self { text, runs, font_size, line_height, placeholder: None, edit: None, math: None, names: Vec::new(), swapped: None }
    }

    pub fn math(mut self, math: InlineMath) -> Self {
        if !math.formulas.is_empty() {
            self.math = Some(math);
        }
        self
    }

    pub fn names(mut self, names: Vec<(Range<usize>, SharedString)>) -> Self {
        self.names = names;
        self
    }

    /// Draws the formulas, and the text as it is shown with them and with
    /// people's present names.
    fn swap(&mut self, font_size: Pixels, line_height: Pixels, window: &mut Window, cx: &mut App) {
        if self.math.is_none() && self.names.is_empty() {
            return;
        }
        let mut runs = self.runs.clone();
        let mut drawn: Vec<(Range<usize>, Result<Formula, SharedString>)> =
            self.names.iter().map(|(range, name)| (range.clone(), Err(name.clone()))).collect();
        let source_background = self.math.as_ref().map(|math| math.source_background);
        for (math, (range, collapse)) in self.math.iter().flat_map(|math| math.formulas.iter().map(move |f| (math, f))) {
            let Some(source) = self.text.get(range.clone()) else { continue };
            match math::formula(source, false, math.color, font_size, window, cx) {
                Ok(formula) if *collapse => drawn.push((range.clone(), Ok(formula))),
                Ok(_) => {}
                Err(_) => recolor(&mut runs, range.clone(), math.error_color),
            }
        }
        if drawn.is_empty() {
            self.swapped = Some((self.text.clone(), runs, Vec::new()));
            return;
        }
        drawn.sort_by_key(|(range, _)| range.start);
        let mut text = String::with_capacity(self.text.len());
        let mut shown_runs = Vec::with_capacity(runs.len() + drawn.len());
        let mut swaps = Vec::with_capacity(drawn.len());
        let mut at = 0;
        for (range, instead) in drawn {
            if range.start < at {
                continue;
            }
            text.push_str(&self.text[at..range.start]);
            shown_runs.extend(slice_runs(&runs, at..range.start));
            let run = slice_runs(&runs, range.clone()).into_iter().next().unwrap_or_else(|| runs[0].clone());
            let start = text.len();
            at = range.end;
            let mut formula = match instead {
                Ok(formula) => formula,
                Err(name) => {
                    text.push_str(&name);
                    shown_runs.push(TextRun { len: name.len(), ..run });
                    swaps.push(Swap { source: range, shown: start..text.len(), formula: None });
                    continue;
                }
            };
            // A tall formula is made small enough to keep to its line.
            let tallest = line_height * 1.2;
            if formula.size.height > tallest {
                let scale = tallest / formula.size.height;
                formula.size = size(formula.size.width * scale, tallest);
                formula.baseline *= scale;
            }
            let font_id = window.text_system().resolve_font(&run.font);
            let dot = window.text_system().advance(font_id, font_size, DOT).map_or(font_size * 0.3, |s| s.width);
            let count = ((formula.size.width + px(4.)) / dot).ceil().max(1.) as usize;
            text.extend(std::iter::repeat_n(DOT, count));
            let background = run.background_color.filter(|background| Some(*background) != source_background);
            shown_runs.push(TextRun {
                len: count * DOT.len_utf8(),
                color: transparent_black(),
                background_color: background,
                underline: None,
                strikethrough: None,
                ..run
            });
            swaps.push(Swap { source: range, shown: start..text.len(), formula: Some(formula) });
        }
        text.push_str(&self.text[at..]);
        shown_runs.extend(slice_runs(&runs, at..self.text.len()));
        self.swapped = Some((text.into(), shown_runs, swaps));
    }

    pub fn placeholder(mut self, text: SharedString, run: TextRun) -> Self {
        self.placeholder = Some((text, run));
        self
    }

    pub fn edit(mut self, edit: EditState) -> Self {
        self.edit = Some(edit);
        self
    }

    fn shown(&self) -> (SharedString, Vec<TextRun>) {
        match &self.placeholder {
            Some((text, run)) if self.text.is_empty() => {
                (text.clone(), vec![TextRun { len: text.len(), ..run.clone() }])
            }
            _ => match &self.swapped {
                Some((text, runs, _)) => (text.clone(), runs.clone()),
                None => (self.text.clone(), self.runs.clone()),
            },
        }
    }
}

pub struct Prepainted {
    layout: Rc<TextLayout>,
    shown: Option<TextLayout>,
}

impl Element for BlockText {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let font_size = self.font_size.to_pixels(window.rem_size());
        let line_height = self.line_height.to_pixels(window.rem_size());
        self.swap(font_size, line_height, window, cx);
        let (text, runs) = self.shown();
        let layout = window.request_measured_layout(style, move |known, available, window, _| {
            let width = known.width.or(match available.width {
                AvailableSpace::Definite(width) => Some(width),
                _ => None,
            });
            let layout = TextLayout::shape(&text, &runs, font_size, line_height, width, window);
            size(width.unwrap_or(layout.width()), layout.height())
        });
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) -> Prepainted {
        let font_size = self.font_size.to_pixels(window.rem_size());
        let line_height = self.line_height.to_pixels(window.rem_size());
        let width = Some(bounds.size.width);
        let layout = match &self.swapped {
            Some((text, runs, swaps)) => TextLayout::shape_swapped(
                text,
                runs,
                swaps.clone(),
                self.text.len(),
                font_size,
                line_height,
                width,
                window,
            ),
            None => TextLayout::shape(&self.text, &self.runs, font_size, line_height, width, window),
        };
        let shown = match &self.placeholder {
            Some(_) if self.text.is_empty() => {
                let (text, runs) = self.shown();
                Some(TextLayout::shape(&text, &runs, font_size, line_height, width, window))
            }
            _ => None,
        };
        Prepainted { layout: Rc::new(layout), shown }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepainted: &mut Prepainted,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = prepainted.layout.clone();
        if let Some(edit) = &self.edit {
            for (part, color) in &edit.marks {
                for rect in layout.selection_rects(part.clone(), bounds.origin) {
                    window.paint_quad(fill(rect, *color));
                }
            }
            for peer in &edit.peers {
                if let Some(selection) = &peer.selection {
                    for rect in layout.selection_rects(selection.clone(), bounds.origin) {
                        window.paint_quad(fill(rect, peer.color.opacity(0.22)));
                    }
                }
            }
            if let Some(selection) = &edit.selection {
                for rect in layout.selection_rects(selection.clone(), bounds.origin) {
                    window.paint_quad(fill(rect, edit.selection_color));
                }
            }
            if edit.takes_input {
                let focus = edit.editor.read(cx).focus_handle(cx);
                window.handle_input(&focus, ElementInputHandler::new(bounds, edit.editor.clone()), cx);
            }
        }
        match &prepainted.shown {
            Some(shown) => shown.paint(bounds.origin, window, cx),
            None => layout.paint(bounds.origin, window, cx),
        }
        if let Some(edit) = &self.edit {
            for peer in &edit.peers {
                if let Some(caret) = peer.caret {
                    peer.paint_caret(bounds.origin + layout.position(caret), layout.line_height, window, cx);
                }
            }
            if let Some(caret) = edit.caret {
                let at = layout.position(caret);
                let caret_bounds = Bounds::new(
                    point(bounds.origin.x + at.x - px(0.5), bounds.origin.y + at.y + layout.line_height * 0.12),
                    size(px(1.5), layout.line_height * 0.76),
                );
                window.paint_quad(fill(caret_bounds, edit.caret_color));
            }
            let id = edit.block_id;
            edit.editor.update(cx, |editor, _| editor.record_layout(id, bounds, layout));
        }
    }
}

/// The runs covering `range` of the text, cut to it.
fn slice_runs(runs: &[TextRun], range: Range<usize>) -> Vec<TextRun> {
    let mut out = Vec::new();
    let mut at = 0;
    for run in runs {
        let (start, end) = (at.max(range.start), (at + run.len).min(range.end));
        if start < end {
            out.push(TextRun { len: end - start, ..run.clone() });
        }
        at += run.len;
    }
    out
}

/// `runs` with the text in `range` in `color`.
fn recolor(runs: &mut Vec<TextRun>, range: Range<usize>, color: Hsla) {
    restyle(runs, range, |run| TextRun { color, ..run });
}

/// `runs` with `change` made to those of the text in `range`.
pub fn restyle(runs: &mut Vec<TextRun>, range: Range<usize>, change: impl Fn(TextRun) -> TextRun) {
    let total: usize = runs.iter().map(|run| run.len).sum();
    let mut changed = slice_runs(runs, 0..range.start);
    changed.extend(slice_runs(runs, range.clone()).into_iter().map(change));
    changed.extend(slice_runs(runs, range.end..total));
    *runs = changed;
}
