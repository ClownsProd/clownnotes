//! The element that lays out and paints one block's text, with its caret
//! and selection when it is being edited.

use std::ops::Range;
use std::rc::Rc;

use gpui_kit::*;

use super::editor::RichEditor;

/// A block's text, shaped and wrapped: one entry per line of the text,
/// each of which may wrap onto several rows.
pub struct TextLayout {
    lines: Vec<(usize, WrappedLine)>,
    pub line_height: Pixels,
    len: usize,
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
        let shaped = window.text_system().shape_text(text.clone(), font_size, runs, width, None).unwrap_or_default();
        let mut lines = Vec::with_capacity(shaped.len());
        let mut start = 0;
        for line in shaped {
            let len = line.len();
            lines.push((start, line));
            start += len + 1;
        }
        Self { lines, line_height, len: text.len() }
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
        let offset = offset.min(self.len);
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
                return start + index.min(line.len());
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
        if start.y == end.y {
            rects.push(Bounds::from_corners(
                point(origin.x + start.x, origin.y + start.y),
                point(origin.x + end.x.max(start.x + px(4.)), origin.y + start.y + lh),
            ));
            return rects;
        }
        let full = self.width().max(px(8.));
        rects.push(Bounds::from_corners(
            point(origin.x + start.x, origin.y + start.y),
            point(origin.x + full.max(start.x + px(6.)), origin.y + start.y + lh),
        ));
        let mut y = start.y + lh;
        while y < end.y {
            rects.push(Bounds::from_corners(point(origin.x, origin.y + y), point(origin.x + full, origin.y + y + lh)));
            y += lh;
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
}

pub struct BlockText {
    text: SharedString,
    runs: Vec<TextRun>,
    font_size: Rems,
    line_height: Rems,
    placeholder: Option<(SharedString, TextRun)>,
    edit: Option<EditState>,
}

impl BlockText {
    pub fn new(text: SharedString, runs: Vec<TextRun>, font_size: Rems, line_height: Rems) -> Self {
        Self { text, runs, font_size, line_height, placeholder: None, edit: None }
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
            _ => (self.text.clone(), self.runs.clone()),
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
        let (text, runs) = self.shown();
        let layout = window.request_measured_layout(style, move |known, available, window, _| {
            let width = known.width.or(match available.width {
                AvailableSpace::Definite(width) => Some(width),
                _ => None,
            });
            let layout = TextLayout::shape(&text, &runs, font_size, line_height, width, window);
            size(width.unwrap_or(layout.width()), layout.height())
        });
        let _ = cx;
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
        let layout = TextLayout::shape(&self.text, &self.runs, font_size, line_height, width, window);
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
