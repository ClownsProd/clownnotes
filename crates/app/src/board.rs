//! The whiteboard of a page.
//!
//! The page's own note lies on it as the first card, followed by further
//! notes (markdown, like the page), cards for other pages, labelled
//! connectors between cards, and freehand lines. Everything lives in the page
//! document, so it syncs like the note and is visible to agents as relations.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use clown_core::doc::{BODY_NODE, Stroke};
use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::page::{PageEvent, PageView};
use crate::rich::{self, Caret};
use crate::theme;
use crate::ui::{self, PagePicker, Picked, Scaled};

const BODY_W: f64 = 480.;
const NOTE_W: f64 = 360.;
const CARD_W: f64 = 240.;
const CARD_H: f64 = 52.;
const MIN_W: f64 = 180.;
/// The height assumed for a card that has not been laid out yet.
const UNMEASURED_H: f32 = 120.;
const MIN_ZOOM: f32 = 0.2;
const MAX_ZOOM: f32 = 3.;
/// How far from a connector, on screen, a click or a tap still selects it.
const EDGE_REACH_MOUSE: f32 = 8.;
const EDGE_REACH_TOUCH: f32 = 22.;
/// How far in from a selected card's right edge a touch still counts as
/// being on its connector dot.
const TOUCH_DOT_REACH: f32 = 36.;
/// How close, in screen pixels, the eraser has to pass to a line to remove it.
const ERASER_REACH: f32 = 10.;

/// Pen colours. The first, empty, is the reader's text colour, which stays
/// visible in light and dark themes alike.
const PEN_COLORS: [&str; 7] = ["", "#e5484d", "#f76b15", "#ffc53d", "#30a46c", "#0090ff", "#8e4ec6"];

#[derive(Clone, PartialEq)]
enum Selected {
    Node(Id),
    Edge(Id),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Select,
    /// The next click on the surface puts a new note there.
    Note,
    Pen,
    Eraser,
}

enum Drag {
    /// Moving the whole surface, with the left button or a finger, or with
    /// the middle button over anything.
    Pan { start: Point<Pixels>, pan: (f32, f32), middle: bool },
    /// Moving a card; the document is updated when the button is released.
    Node { id: Id, start: Point<Pixels>, dx: f32, dy: f32 },
    /// Changing a card's width.
    Resize { id: Id, start: Point<Pixels>, dw: f32 },
    /// Pulling a connector out of a card towards the pointer.
    Connect { from: Id, at: Point<Pixels> },
    /// Drawing a line; points are board coordinates.
    Draw { points: Vec<(f64, f64)> },
    Erase,
}

pub struct BoardUi {
    pan: (f32, f32),
    zoom: f32,
    selected: Option<Selected>,
    drag: Option<Drag>,
    tool: Tool,
    /// Index into [`PEN_COLORS`].
    color: usize,
    thick: bool,
    /// The card whose text is open in the note editor.
    editing: Option<Id>,
    /// Where the surface is in the window, recorded while painting.
    bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Where the tool bars are; a touch that starts on one is not a drawing.
    bars: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    /// Heights of the cards that are as tall as their content, in board
    /// units, as last laid out.
    heights: Rc<RefCell<HashMap<Id, f32>>>,
    picker: Option<(Entity<PagePicker>, Subscription)>,
    focus: FocusHandle,
}

impl BoardUi {
    pub fn new(compact: bool, focus: FocusHandle) -> Self {
        Self {
            // The page's note sits at the board's origin; start with it in view.
            pan: if compact { (16., 72.) } else { (96., 64.) },
            zoom: if compact { 0.7 } else { 1. },
            selected: None,
            drag: None,
            tool: Tool::Select,
            color: 0,
            thick: false,
            editing: None,
            bounds: Rc::new(Cell::new(Bounds::default())),
            bars: Rc::new(RefCell::new(Vec::new())),
            heights: Rc::new(RefCell::new(HashMap::new())),
            picker: None,
            focus,
        }
    }
}

fn f(pixels: Pixels) -> f32 {
    pixels.into()
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn center(self) -> (f32, f32) {
        (self.x + self.w / 2., self.y + self.h / 2.)
    }

    fn contains(self, (px, py): (f32, f32)) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    /// Where a connector to `target` leaves this rectangle: the middle of the
    /// side that faces the target, and that side's outward direction.
    fn anchor_towards(self, target: (f32, f32)) -> ((f32, f32), (f32, f32)) {
        let (cx, cy) = self.center();
        let (dx, dy) = (target.0 - cx, target.1 - cy);
        // Compared against the rectangle's own proportions, so a wide card
        // still uses its top or bottom for something mostly above or below.
        if dx.abs() * self.h >= dy.abs() * self.w {
            let side = if dx >= 0. { 1. } else { -1. };
            ((cx + side * self.w / 2., cy), (side, 0.))
        } else {
            let side = if dy >= 0. { 1. } else { -1. };
            ((cx, cy + side * self.h / 2.), (0., side))
        }
    }
}

/// A connector: a curve that leaves and arrives square to the cards' sides.
#[derive(Clone, Copy)]
struct Curve {
    from: (f32, f32),
    c1: (f32, f32),
    c2: (f32, f32),
    to: (f32, f32),
    color: Hsla,
}

impl Curve {
    fn between(from: Rect, to: Rect, color: Hsla) -> Self {
        let (start, out) = from.anchor_towards(to.center());
        let (end, into) = to.anchor_towards(from.center());
        Self::new(start, out, end, into, color)
    }

    /// `out` and `into` are the outward directions of the sides at each end.
    fn new(start: (f32, f32), out: (f32, f32), end: (f32, f32), into: (f32, f32), color: Hsla) -> Self {
        let distance = ((end.0 - start.0).powi(2) + (end.1 - start.1).powi(2)).sqrt();
        let reach = (distance * 0.4).clamp(12., 160.);
        Self {
            from: start,
            c1: (start.0 + out.0 * reach, start.1 + out.1 * reach),
            c2: (end.0 + into.0 * reach, end.1 + into.1 * reach),
            to: end,
            color,
        }
    }

    fn middle(&self) -> (f32, f32) {
        let at = |a: f32, b: f32, c: f32, d: f32| (a + 3. * b + 3. * c + d) / 8.;
        (at(self.from.0, self.c1.0, self.c2.0, self.to.0), at(self.from.1, self.c1.1, self.c2.1, self.to.1))
    }

    fn point(&self, t: f32) -> (f32, f32) {
        let u = 1. - t;
        let (a, b, c, d) = (u * u * u, 3. * u * u * t, 3. * u * t * t, t * t * t);
        (
            a * self.from.0 + b * self.c1.0 + c * self.c2.0 + d * self.to.0,
            a * self.from.1 + b * self.c1.1 + c * self.c2.1 + d * self.to.1,
        )
    }

    /// Whether `at` is within `reach` of the curve.
    fn passes_near(&self, at: (f32, f32), reach: f32) -> bool {
        let points: Vec<(f64, f64)> = (0..=32)
            .map(|step| self.point(step as f32 / 32.))
            .map(|(x, y)| (x as f64, y as f64))
            .collect();
        near_line(&points, (at.0 as f64, at.1 as f64), reach as f64)
    }

    /// The direction the curve arrives in, as a unit vector.
    fn arrival(&self) -> (f32, f32) {
        let (mut dx, mut dy) = (self.to.0 - self.c2.0, self.to.1 - self.c2.1);
        if dx == 0. && dy == 0. {
            (dx, dy) = (self.to.0 - self.from.0, self.to.1 - self.from.1);
        }
        let length = (dx * dx + dy * dy).sqrt().max(0.001);
        (dx / length, dy / length)
    }
}

/// Whether `point` is within `reach` of the line through `points`.
fn near_line(points: &[(f64, f64)], point: (f64, f64), reach: f64) -> bool {
    let distance = |a: (f64, f64), b: (f64, f64)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length = dx * dx + dy * dy;
        let t = if length == 0. { 0. } else { (((point.0 - a.0) * dx + (point.1 - a.1) * dy) / length).clamp(0., 1.) };
        ((point.0 - a.0 - t * dx).powi(2) + (point.1 - a.1 - t * dy).powi(2)).sqrt()
    };
    match points {
        [] => false,
        [only] => distance(*only, *only) <= reach,
        _ => points.windows(2).any(|pair| distance(pair[0], pair[1]) <= reach),
    }
}

fn ink(color: &str, cx: &App) -> Hsla {
    match color.strip_prefix('#').and_then(|hex| u32::from_str_radix(hex, 16).ok()) {
        Some(hex) if color.len() == 7 => rgb(hex).into(),
        _ => cx.theme().foreground,
    }
}

/// Paints a freehand line through `points` (window coordinates), rounding its corners.
fn paint_line(points: &[Point<Pixels>], width: Pixels, color: Hsla, window: &mut Window) {
    let Some(first) = points.first() else { return };
    let mut path = PathBuilder::stroke(width);
    path.move_to(*first);
    match points {
        [_] => path.line_to(point(first.x + width / 2., first.y)),
        [_, last] => path.line_to(*last),
        _ => {
            // Through the midpoints, with the drawn points as control points.
            for pair in points[1..].windows(2) {
                let middle = point((pair[0].x + pair[1].x) / 2., (pair[0].y + pair[1].y) / 2.);
                path.curve_to(middle, pair[0]);
            }
            path.line_to(points[points.len() - 1]);
        }
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

impl PageView {
    // ---- What is on the board ----

    /// Whether `node` is this page's own note.
    fn is_body(&self, node: &BoardNode) -> bool {
        node.page_id.as_deref() == Some(self.page.id.as_str())
    }

    /// Whether a card is as tall as its content rather than a fixed height.
    fn grows(&self, node: &BoardNode) -> bool {
        self.is_body(node) || node.kind == NodeKind::Text
    }

    /// The board and its cards in drawing order. The page's own note always
    /// comes first; until it has been moved it is not in the document and
    /// sits at the origin.
    fn board_cards(&self) -> (Board, Vec<BoardNode>) {
        let board = self.doc.board();
        let body = board.nodes.iter().find(|node| self.is_body(node)).cloned().unwrap_or_else(|| BoardNode {
            id: BODY_NODE.to_owned(),
            kind: NodeKind::Page,
            page_id: Some(self.page.id.clone()),
            text: String::new(),
            x: 0.,
            y: 0.,
            w: BODY_W,
            h: 0.,
            color: None,
        });
        let mut cards = vec![body.clone()];
        cards.extend(board.nodes.iter().filter(|node| node.id != body.id).cloned());
        (board, cards)
    }

    fn node_rect(&self, node: &BoardNode) -> Rect {
        let (zoom, (pan_x, pan_y)) = (self.board.zoom, self.board.pan);
        let (mut x, mut y) = (node.x as f32 * zoom + pan_x, node.y as f32 * zoom + pan_y);
        let mut w = node.w.max(MIN_W) as f32;
        match &self.board.drag {
            Some(Drag::Node { id, dx, dy, .. }) if *id == node.id => {
                x += dx;
                y += dy;
            }
            Some(Drag::Resize { id, dw, .. }) if *id == node.id => w = (w + dw / zoom).max(MIN_W as f32),
            _ => {}
        }
        let h = if self.grows(node) {
            self.board.heights.borrow().get(&node.id).copied().unwrap_or(UNMEASURED_H)
        } else {
            CARD_H as f32
        };
        Rect { x, y, w: w * zoom, h: h * zoom }
    }

    /// Pointer position relative to the surface's corner.
    /// The connector at a point on screen, the topmost when several are.
    /// With `line` false only its label (or dot) counts, which sits above
    /// the cards; its line runs beneath them.
    fn edge_at(&self, position: Point<Pixels>, reach: f32, line: bool) -> Option<Id> {
        let at = self.surface_point(position);
        let zoom = self.board.zoom;
        let (board, cards) = self.board_cards();
        let rect_of = |id: &str| cards.iter().find(|n| n.id == id).map(|n| self.node_rect(n));
        board
            .edges
            .iter()
            .rev()
            .find(|edge| {
                let (Some(from), Some(to)) = (rect_of(&edge.from), rect_of(&edge.to)) else { return false };
                let curve = Curve::between(from, to, Hsla::default());
                let middle = curve.middle();
                // Roughly the label's size, as it is drawn on the middle.
                let half_width = (edge.label.chars().count().max(1) as f32 * 3.5 + 8.).min(80.) * zoom;
                let on_label = (at.0 - middle.0).abs() <= half_width.max(reach)
                    && (at.1 - middle.1).abs() <= (11. * zoom).max(reach);
                on_label || line && curve.passes_near(at, reach)
            })
            .map(|edge| edge.id.clone())
    }

    fn surface_point(&self, position: Point<Pixels>) -> (f32, f32) {
        let origin = self.board.bounds.get().origin;
        (f(position.x - origin.x), f(position.y - origin.y))
    }

    /// Pointer position in board coordinates.
    fn board_point(&self, position: Point<Pixels>) -> (f64, f64) {
        let (x, y) = self.surface_point(position);
        (((x - self.board.pan.0) / self.board.zoom) as f64, ((y - self.board.pan.1) / self.board.zoom) as f64)
    }

    /// The board coordinate at the middle of the visible surface.
    fn visible_center(&self) -> (f64, f64) {
        let size = self.board.bounds.get().size;
        let (zoom, (pan_x, pan_y)) = (self.board.zoom, self.board.pan);
        (((f(size.width) / 2. - pan_x) / zoom) as f64, ((f(size.height) / 2. - pan_y) / zoom) as f64)
    }

    // ---- Changing the board ----

    fn change_board(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&PageDoc) -> Result<(), doc::DocError>) {
        if self.read_only() {
            return;
        }
        // Each change to the board is undone on its own.
        self.undo_checkpoint();
        if let Err(error) = change(&self.doc) {
            log::error!("whiteboard change failed: {error}");
        }
        self.flush(cx);
        self.undo_checkpoint();
        cx.notify();
    }

    /// Adds a note, or a card for `page_id`, with its top left corner at
    /// `at` (board coordinates) or else in the middle of what is visible.
    fn add_node(&mut self, page_id: Option<Id>, at: Option<(f64, f64)>, cx: &mut Context<Self>) -> BoardNode {
        let is_page = page_id.is_some();
        let (w, h) = if is_page { (CARD_W, CARD_H) } else { (NOTE_W, 0.) };
        let (x, y) = at.unwrap_or_else(|| {
            let (center_x, center_y) = self.visible_center();
            // Offset repeated additions so new cards do not hide each other.
            let nudge = (self.doc.board().nodes.len() % 6) as f64 * 18.;
            (center_x - w / 2. + nudge, center_y - 60. + nudge)
        });
        let node = BoardNode {
            id: self.doc.new_id(),
            kind: if is_page { NodeKind::Page } else { NodeKind::Text },
            page_id,
            text: String::new(),
            x,
            y,
            w,
            h,
            color: None,
        };
        self.board.tool = Tool::Select;
        self.board.selected = Some(Selected::Node(node.id.clone()));
        self.change_board(cx, |doc| doc.put_node(&node));
        node
    }

    /// Adds an empty note at `position` in the window and opens it for writing.
    fn add_note(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_note_edit(cx);
        let at = self.board_point(position);
        let node = self.add_node(None, Some(at), cx);
        // After the click that placed it has run its course: the surface
        // takes the focus on a press, and would take it from the new note.
        cx.defer_in(window, move |this, window, cx| this.start_note_edit(&node, window, cx));
    }

    fn open_page_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on_board: Vec<Id> = self.doc.board().nodes.into_iter().filter_map(|n| n.page_id).collect();
        let pages: Vec<(Id, String)> = self
            .titles
            .iter()
            .filter(|(id, _)| !on_board.contains(id) && **id != self.page.id)
            .map(|(id, title)| (id.clone(), title.clone()))
            .collect();
        let picker = cx.new(|cx| PagePicker::new(pages, window, cx));
        let subscription = cx.subscribe_in(&picker, window, |this, _, Picked(id): &Picked, window, cx| {
            this.add_node(Some(id.clone()), None, cx);
            this.board.picker = None;
            window.close_dialog(cx);
        });
        self.board.picker = Some((picker.clone(), subscription));
        window.open_dialog(cx, move |dialog, window, _| {
            dialog.title("Add a page card").width(ui::dialog_width(480., window)).child(picker.clone())
        });
    }

    fn prompt_label(&mut self, edge: BoardEdge, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let initial = edge.label.clone();
        ui::prompt_text("Connection label", &initial, "Save", false, window, cx, move |label, _, cx| {
            let mut edge = edge.clone();
            edge.label = label.trim().to_owned();
            let _ = view.update(cx, |this, cx| this.change_board(cx, |doc| doc.put_edge(&edge)));
        });
    }

    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        match self.board.selected.take() {
            // The page's own note belongs to the page; it cannot be removed from its board.
            Some(Selected::Node(id)) => {
                let (_, cards) = self.board_cards();
                if cards.iter().any(|node| node.id == id && !self.is_body(node)) {
                    self.board.heights.borrow_mut().remove(&id);
                    self.change_board(cx, |doc| doc.remove_node(&id));
                } else {
                    self.board.selected = Some(Selected::Node(id));
                }
            }
            Some(Selected::Edge(id)) => self.change_board(cx, |doc| doc.remove_edge(&id)),
            None => {}
        }
    }

    // ---- Writing in a card ----

    /// Opens a note, or the page's own note, for writing where it lies.
    fn start_note_edit(&mut self, node: &BoardNode, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() || !self.loaded || !self.grows(node) {
            return;
        }
        let text = if self.is_body(node) { self.doc.text() } else { node.text.clone() };
        let end = text.len();
        self.board.editing = Some(node.id.clone());
        self.board.selected = Some(Selected::Node(node.id.clone()));
        let _ = end;
        self.note_editor.update(cx, |editor, cx| {
            editor.set_markdown(&text, Caret::Keep, cx);
            editor.focus_end(window, cx);
        });
        cx.notify();
    }

    /// The note editor changed: write its text to the card it belongs to.
    pub(crate) fn on_note_edit(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.board.editing.clone() else { return };
        let value = self.note_editor.read(cx).markdown().to_owned();
        let (_, cards) = self.board_cards();
        let Some(mut node) = cards.into_iter().find(|node| node.id == id) else { return };
        if self.is_body(&node) {
            self.set_body(&value, cx);
        } else if node.text != value && !self.read_only() {
            // Typing in a note is undone in bursts, like typing in the page.
            node.text = value;
            if let Err(error) = self.doc.put_node(&node) {
                log::error!("could not record an edit: {error}");
            }
            self.flush(cx);
            self.undo_edited();
            cx.notify();
        }
    }

    pub(crate) fn stop_note_edit(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.board.editing.take() else { return };
        // A note that was added and left empty is not kept.
        let empty_note = self
            .doc
            .board()
            .nodes
            .iter()
            .any(|node| node.id == id && node.kind == NodeKind::Text && node.text.trim().is_empty());
        if empty_note {
            self.board.heights.borrow_mut().remove(&id);
            self.board.selected = None;
            self.change_board(cx, |doc| doc.remove_node(&id));
        }
        cx.notify();
    }

    /// After a change from elsewhere: keeps the note editor showing the
    /// card's current text. `before` is the note's text before the change.
    pub(crate) fn sync_note_editor(&mut self, before: &str, window: &mut Window, cx: &mut Context<Self>) {
        let _ = (before, window);
        let Some(id) = self.board.editing.clone() else { return };
        let (_, cards) = self.board_cards();
        let Some(node) = cards.into_iter().find(|node| node.id == id) else {
            self.board.editing = None; // deleted by someone else
            return;
        };
        let text = if self.is_body(&node) { self.doc.text() } else { node.text };
        self.note_editor.update(cx, |editor, cx| editor.set_markdown(&text, Caret::Keep, cx));
    }

    // ---- Zoom ----

    fn set_zoom(&mut self, zoom: f32, around: (f32, f32), cx: &mut Context<Self>) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let ratio = zoom / self.board.zoom;
        // Keep the board point under `around` where it is.
        self.board.pan =
            (around.0 - (around.0 - self.board.pan.0) * ratio, around.1 - (around.1 - self.board.pan.1) * ratio);
        self.board.zoom = zoom;
        cx.notify();
    }

    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        let size = self.board.bounds.get().size;
        self.set_zoom(self.board.zoom * factor, (f(size.width) / 2., f(size.height) / 2.), cx);
    }

    // ---- Pointer ----

    fn set_tool(&mut self, tool: Tool, cx: &mut Context<Self>) {
        self.stop_note_edit(cx);
        self.board.tool = tool;
        if tool != Tool::Select {
            self.board.selected = None;
        }
        cx.notify();
    }

    /// A press on the surface itself, not on a card.
    fn surface_pressed(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if self.board.tool == Tool::Note && !self.read_only() {
            self.add_note(position, window, cx);
            return;
        }
        self.stop_note_edit(cx);
        self.board.drag = Some(match self.board.tool {
            Tool::Pen if !self.read_only() => Drag::Draw { points: vec![self.board_point(position)] },
            Tool::Eraser if !self.read_only() => {
                self.erase_at(position, cx);
                Drag::Erase
            }
            _ => {
                self.board.selected = if self.board.tool == Tool::Select && !self.read_only() {
                    self.edge_at(position, EDGE_REACH_MOUSE, true).map(Selected::Edge)
                } else {
                    None
                };
                Drag::Pan { start: position, pan: self.board.pan, middle: false }
            }
        });
        cx.notify();
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let at = self.board_point(position);
        let zoom = self.board.zoom as f64;
        match self.board.drag.as_mut() {
            Some(Drag::Pan { start, pan, .. }) => {
                self.board.pan = (pan.0 + f(position.x - start.x), pan.1 + f(position.y - start.y));
            }
            Some(Drag::Node { start, dx, dy, .. }) => {
                *dx = f(position.x - start.x);
                *dy = f(position.y - start.y);
            }
            Some(Drag::Resize { start, dw, .. }) => *dw = f(position.x - start.x),
            Some(Drag::Connect { at, .. }) => *at = position,
            Some(Drag::Draw { points }) => {
                // A point every pixel and a half on screen is plenty.
                let far_enough = points
                    .last()
                    .is_none_or(|last| ((at.0 - last.0).powi(2) + (at.1 - last.1).powi(2)).sqrt() * zoom >= 1.5);
                if far_enough {
                    points.push(at);
                }
            }
            Some(Drag::Erase) => self.erase_at(position, cx),
            None => return,
        }
        cx.notify();
    }

    fn board_pointer_moved(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.board.drag.is_none() {
            return;
        }
        let button = if matches!(self.board.drag, Some(Drag::Pan { middle: true, .. })) {
            MouseButton::Middle
        } else {
            MouseButton::Left
        };
        if event.pressed_button != Some(button) {
            // The button was released outside the surface.
            self.board_pointer_released(event.position, cx);
            return;
        }
        self.drag_to(event.position, cx);
    }

    fn board_pointer_released(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let zoom = self.board.zoom as f64;
        let (board, cards) = self.board_cards();
        match self.board.drag.take() {
            Some(Drag::Node { id, dx, dy, .. }) => {
                if (dx != 0. || dy != 0.)
                    && let Some(mut node) = cards.into_iter().find(|n| n.id == id)
                {
                    node.x += dx as f64 / zoom;
                    node.y += dy as f64 / zoom;
                    self.change_board(cx, |doc| doc.put_node(&node));
                }
            }
            Some(Drag::Resize { id, dw, .. }) => {
                if dw != 0.
                    && let Some(mut node) = cards.into_iter().find(|n| n.id == id)
                {
                    node.w = (node.w.max(MIN_W) + dw as f64 / zoom).max(MIN_W);
                    self.change_board(cx, |doc| doc.put_node(&node));
                }
            }
            Some(Drag::Connect { from, .. }) => {
                let pointer = self.surface_point(position);
                let target = cards.iter().rev().find(|n| n.id != from && self.node_rect(n).contains(pointer));
                let duplicate = |to: &str| board.edges.iter().any(|e| e.from == from && e.to == to);
                if let (Some(source), Some(target)) = (cards.iter().find(|n| n.id == from), target)
                    && !duplicate(&target.id)
                {
                    let edge = BoardEdge {
                        id: self.doc.new_id(),
                        from: from.clone(),
                        to: target.id.clone(),
                        label: String::new(),
                        color: String::new(),
                    };
                    self.board.selected = Some(Selected::Edge(edge.id.clone()));
                    // The page's own note is only in the document once something refers to it.
                    let (source, target) = (source.clone(), target.clone());
                    self.change_board(cx, |doc| {
                        doc.put_node(&source)?;
                        doc.put_node(&target)?;
                        doc.put_edge(&edge)
                    });
                }
            }
            Some(Drag::Draw { points }) => {
                let stroke = Stroke {
                    id: self.doc.new_id(),
                    points,
                    color: PEN_COLORS[self.board.color.min(PEN_COLORS.len() - 1)].to_owned(),
                    width: if self.board.thick { 6. } else { 2.5 },
                };
                self.change_board(cx, |doc| doc.put_stroke(&stroke));
            }
            Some(Drag::Pan { .. } | Drag::Erase) | None => {}
        }
        cx.notify();
    }

    /// Removes the lines the eraser is on.
    fn erase_at(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let at = self.board_point(position);
        let reach = (ERASER_REACH / self.board.zoom) as f64;
        let hit: Vec<Id> = self
            .doc
            .board()
            .strokes
            .into_iter()
            .filter(|stroke| near_line(&stroke.points, at, reach + stroke.width / 2.))
            .map(|stroke| stroke.id)
            .collect();
        if !hit.is_empty() {
            self.change_board(cx, |doc| hit.iter().try_for_each(|id| doc.remove_stroke(id)));
        }
    }

    /// A finger dragging on the surface. With the pen or the eraser it draws
    /// or erases. Otherwise a drag that starts on a card moves it, or pulls a
    /// connector out of the selected card's dot, and any other is left to the
    /// platform, which turns it into panning. Returns whether the drag is taken.
    fn board_touch_drag(&mut self, event: &TouchDragEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match event.phase {
            TouchPhase::Started => {
                let start = event.start_position;
                let on_bar = self.board.bars.borrow().iter().any(|bar| bar.contains(&start));
                if on_bar || !self.board.bounds.get().contains(&start) {
                    return false;
                }
                let at = self.surface_point(start);
                let (_, cards) = self.board_cards();
                let hit = cards.iter().rev().find(|node| self.node_rect(node).contains(at)).cloned();
                let drawing = matches!(self.board.tool, Tool::Pen | Tool::Eraser) && !self.read_only();
                // A connector's label is above the cards: a tap on it selects
                // the connector when the touch ends, as on the empty surface.
                let on_label = self.board.tool == Tool::Select
                    && !self.read_only()
                    && self.edge_at(start, EDGE_REACH_TOUCH / 2., false).is_some();
                if (hit.is_none() || on_label) && !drawing && self.board.tool != Tool::Note {
                    // The surface pans in every direction at once; the
                    // platform's own panning keeps to one axis.
                    self.board.drag = Some(Drag::Pan { start, pan: self.board.pan, middle: false });
                    return true;
                }
                if self.read_only() {
                    return false;
                }
                if drawing {
                    self.surface_pressed(start, window, cx);
                    return true;
                }
                if self.board.tool == Tool::Note {
                    return false; // a tap places the note; a drag still moves the surface
                }
                if self.board.editing.is_some() {
                    return false; // the touch belongs to the text being written
                }
                let Some(node) = hit.as_ref() else { return false };
                let rect = self.node_rect(node);
                // The dot is small; a finger gets the card's whole right end.
                let on_dot = self.board.selected == Some(Selected::Node(node.id.clone()))
                    && at.0 >= rect.x + rect.w - TOUCH_DOT_REACH;
                self.board.drag = Some(if on_dot {
                    Drag::Connect { from: node.id.clone(), at: event.position }
                } else {
                    Drag::Node { id: node.id.clone(), start, dx: 0., dy: 0. }
                });
                self.board.selected = Some(Selected::Node(node.id.clone()));
            }
            TouchPhase::Moved => {
                if self.board.drag.is_none() {
                    return false;
                }
                self.drag_to(event.position, cx);
            }
            TouchPhase::Ended => {
                let Some(drag) = &self.board.drag else { return false };
                // A tap on a connector selects it; on the empty surface it
                // lets go of the selection.
                if let Drag::Pan { start, .. } = drag
                    && (f(event.position.x - start.x).abs() + f(event.position.y - start.y).abs()) < 8.
                {
                    let start = *start;
                    self.board.selected = if self.board.tool == Tool::Select && !self.read_only() {
                        self.edge_at(start, EDGE_REACH_TOUCH, true).map(Selected::Edge)
                    } else {
                        None
                    };
                    self.stop_note_edit(cx);
                }
                self.board_pointer_released(event.position, cx);
            }
            // The system took the touch away: nothing was moved or drawn.
            TouchPhase::Cancelled => self.board.drag = None,
        }
        cx.notify();
        true
    }

    fn board_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if self.board.editing.is_some() {
            // Typing goes to the note; only Escape is the board's.
            if key == "escape" {
                self.stop_note_edit(cx);
                window.focus(&self.board.focus, cx);
            }
            return;
        }
        if self.read_only() {
            return;
        }
        let modifiers = &event.keystroke.modifiers;
        if (modifiers.control || modifiers.platform) && !modifiers.alt {
            match (key, modifiers.shift) {
                ("z", false) => self.undo(false, window, cx),
                ("z", true) | ("y", false) => self.undo(true, window, cx),
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        if modifiers.modified() {
            return;
        }
        match key {
            "delete" | "backspace" => self.delete_selected(cx),
            "escape" => {
                self.board.selected = None;
                self.set_tool(Tool::Select, cx);
            }
            "v" => self.set_tool(Tool::Select, cx),
            "p" => self.set_tool(Tool::Pen, cx),
            "e" => self.set_tool(Tool::Eraser, cx),
            "n" => self.set_tool(Tool::Note, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    // ---- Rendering ----

    /// A bar floating over the surface. It takes the clicks made on it and
    /// records where it is, so that touches on it are not taken for drawing.
    fn bar(&self, cx: &mut Context<Self>) -> Div {
        let bars = self.board.bars.clone();
        h_flex()
            .relative()
            .gap_1()
            .p_1()
            .rounded_xl()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .shadow_md()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                canvas(move |bounds, _, _| bars.borrow_mut().push(bounds), |_, _, _, _| {}).absolute().size_full(),
            )
    }

    /// The bar of tools at the bottom, with the options of the current tool
    /// or the actions for the selection above it.
    fn render_tools(&self, board: &Board, cards: &[BoardNode], cx: &mut Context<Self>) -> impl IntoElement {
        let tool = self.board.tool;
        let tool_button =
            |id: &'static str, icon: Lucide, tip: &'static str, this_tool: Tool, cx: &mut Context<Self>| {
                Button::new(id)
                    .ghost()
                    .icon(icon)
                    .tooltip(tip)
                    .selected(tool == this_tool)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_tool(this_tool, cx)))
            };
        let tools = self
            .bar(cx)
            .child(tool_button("tool-select", Lucide::MousePointer2, "Select and move (V)", Tool::Select, cx))
            .child(tool_button("tool-note", Lucide::StickyNote, "Note: then click where it goes (N)", Tool::Note, cx))
            .child(
                Button::new("tool-page")
                    .ghost()
                    .icon(IconName::FileText)
                    .tooltip("Add a card for another page")
                    .on_click(cx.listener(|this, _, window, cx| this.open_page_picker(window, cx))),
            )
            .child(div().w(px(1.)).h_5().bg(cx.theme().border))
            .child(tool_button("tool-pen", Lucide::Pencil, "Draw (P)", Tool::Pen, cx))
            .child(tool_button("tool-eraser", Lucide::Eraser, "Erase drawings (E)", Tool::Eraser, cx));

        // What sits above the tools depends on what is going on.
        let options = if tool == Tool::Pen {
            let mut bar = self.bar(cx).px_2().gap_2();
            for (ix, color) in PEN_COLORS.iter().enumerate() {
                let chosen = self.board.color == ix;
                bar = bar.child(
                    div()
                        .id(("pen-color", ix))
                        .size_5()
                        .rounded_full()
                        .border_2()
                        .border_color(if chosen { cx.theme().primary } else { cx.theme().border })
                        .bg(ink(color, cx))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.board.color = ix;
                            cx.notify();
                        })),
                );
            }
            let width = |id: &'static str, label: &'static str, thick: bool, cx: &mut Context<Self>| {
                Button::new(id).ghost().xsmall().label(label).selected(self.board.thick == thick).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.board.thick = thick;
                        cx.notify();
                    }),
                )
            };
            Some(
                bar.child(div().w(px(1.)).h_4().bg(cx.theme().border))
                    .child(width("pen-thin", "Thin", false, cx))
                    .child(width("pen-thick", "Thick", true, cx)),
            )
        } else {
            self.render_selection_actions(board, cards, cx)
        };

        v_flex()
            .absolute()
            .bottom_4()
            .left_0()
            .right_0()
            .items_center()
            .gap_2()
            .children(options)
            .when(!self.read_only(), |this| this.child(tools))
    }

    /// What can be done with the selected card or connector.
    fn render_selection_actions(&self, board: &Board, cards: &[BoardNode], cx: &mut Context<Self>) -> Option<Div> {
        let read_only = self.read_only();
        let node = match &self.board.selected {
            Some(Selected::Node(id)) => cards.iter().find(|n| &n.id == id).cloned(),
            _ => None,
        };
        let edge = match &self.board.selected {
            Some(Selected::Edge(id)) if !read_only => board.edges.iter().find(|e| &e.id == id).cloned(),
            _ => None,
        };
        let is_body = node.as_ref().is_some_and(|node| self.is_body(node));
        // A card of another page that still exists can be followed to it.
        let open = node
            .as_ref()
            .filter(|_| !is_body)
            .and_then(|node| node.page_id.clone())
            .filter(|page_id| self.titles.contains_key(page_id));
        let write = node.clone().filter(|node| !read_only && self.grows(node) && self.board.editing.is_none());
        let can_delete = !read_only && (edge.is_some() || node.is_some() && !is_body);
        if open.is_none() && write.is_none() && edge.is_none() && !can_delete {
            return None;
        }
        Some(
            self.bar(cx)
                .when_some(open, |this, page_id| {
                    this.child(
                        Button::new("board-open-page")
                            .ghost()
                            .small()
                            .label("Open page")
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(PageEvent::Open(page_id.clone())))),
                    )
                })
                .when_some(write, |this, node| {
                    this.child(Button::new("board-write").ghost().small().label("Edit").on_click(cx.listener(
                        move |this, _, window, cx| this.start_note_edit(&node, window, cx),
                    )))
                })
                .when_some(edge, |mut this, edge| {
                    for (ix, color) in PEN_COLORS.iter().enumerate() {
                        let chosen = edge.color == *color;
                        let mut recolored = edge.clone();
                        recolored.color = (*color).to_owned();
                        this = this.child(
                            div()
                                .id(("edge-color", ix))
                                .size_5()
                                .mx_0p5()
                                .rounded_full()
                                .border_2()
                                .border_color(if chosen { cx.theme().primary } else { cx.theme().border })
                                .bg(if color.is_empty() { cx.theme().muted_foreground } else { ink(color, cx) })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let edge = recolored.clone();
                                    this.change_board(cx, |doc| doc.put_edge(&edge));
                                })),
                        );
                    }
                    this.child(div().w(px(1.)).h_4().mx_1().bg(cx.theme().border)).child(
                        Button::new("board-label").ghost().small().label("Label…").on_click(cx.listener(
                            move |this, _, window, cx| this.prompt_label(edge.clone(), window, cx),
                        )),
                    )
                })
                .when(can_delete, |this| {
                    this.child(
                        Button::new("board-delete")
                            .ghost()
                            .small()
                            .icon(IconName::Delete)
                            .tooltip("Delete (Del)")
                            .on_click(cx.listener(|this, _, _, cx| this.delete_selected(cx))),
                    )
                }),
        )
    }

    fn render_zoom(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let bar = self
            .bar(cx)
            .child(
                Button::new("board-zoom-out")
                    .ghost()
                    .small()
                    .icon(IconName::Minus)
                    .tooltip("Zoom out")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1. / 1.2, cx))),
            )
            .child(
                Button::new("board-zoom-reset")
                    .ghost()
                    .small()
                    .label(format!("{}%", (self.board.zoom * 100.).round() as i32))
                    .tooltip("Back to 100%")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1. / this.board.zoom, cx))),
            )
            .child(
                Button::new("board-zoom-in")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .tooltip("Zoom in")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1.2, cx))),
            );
        // Beside the tools where there is room for both, above them where there is not.
        div()
            .absolute()
            .when(compact, |this| this.top_3().right_3())
            .when(!compact, |this| this.bottom_4().left_4())
            .child(bar)
    }

    fn render_node(&self, node: &BoardNode, cx: &mut Context<Self>) -> impl IntoElement {
        let rect = self.node_rect(node);
        let zoom = self.board.zoom;
        let read_only = self.read_only();
        let selected = self.board.selected == Some(Selected::Node(node.id.clone()));
        let editing = self.board.editing.as_deref() == Some(node.id.as_str());
        let (is_body, grows) = (self.is_body(node), self.grows(node));
        let muted = cx.theme().muted_foreground;

        // Everything inside is sized in rems, which `Scaled` ties to the zoom.
        let content = if is_body {
            let text = self.doc.text();
            v_flex()
                .p(rems(1.25))
                .gap(rems(0.5))
                .child(div().text_size(rems(1.6)).line_height(rems(2.)).font_bold().child(self.page.title.clone()))
                .child(if editing {
                    self.render_note_editor(cx)
                } else if text.trim().is_empty() {
                    div()
                        .text_color(muted)
                        .child(if read_only { "" } else { "Double-click to write." })
                        .into_any_element()
                } else {
                    rich::render_static(&text, cx)
                })
        } else if node.kind == NodeKind::Text {
            v_flex().p(rems(1.)).child(if editing {
                self.render_note_editor(cx)
            } else if node.text.trim().is_empty() {
                div().text_color(muted).child("Empty note").into_any_element()
            } else {
                rich::render_static(&node.text, cx)
            })
        } else {
            let (title, missing) = match node.page_id.as_ref().and_then(|id| self.titles.get(id)) {
                Some(title) => (title.clone(), false),
                // A reader of a public link sees only the pages of that link.
                None => (if read_only { "Page outside this link" } else { "Deleted page" }.to_owned(), true),
            };
            v_flex().h_full().justify_center().px(rems(0.9)).child(
                h_flex()
                    .gap(rems(0.5))
                    .when(missing, |this| this.text_color(muted))
                    .child(Icon::new(IconName::FileText))
                    .child(div().flex_1().min_w_0().truncate().font_medium().child(title)),
            )
        };

        // Cards that follow their content report how tall that made them.
        let measure = grows.then(|| {
            let (heights, view, id) = (self.board.heights.clone(), cx.entity().downgrade(), node.id.clone());
            canvas(
                move |bounds, _, cx| {
                    let height = f(bounds.size.height) / zoom;
                    let changed = heights.borrow().get(&id).is_none_or(|known| (known - height).abs() > 0.5);
                    if changed {
                        heights.borrow_mut().insert(id, height);
                        // Connectors were laid out for the old height.
                        cx.defer(move |cx| {
                            let _ = view.update(cx, |_, cx| cx.notify());
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full()
        });

        let node_for_down = node.clone();
        let (from, resized) = (node.id.clone(), node.id.clone());
        // Per card, so that hovering one card reveals only its own connector dot.
        let hover_group = SharedString::from(format!("board-node-{}", node.id));
        let handles = !read_only && matches!(self.board.tool, Tool::Select | Tool::Note) && !editing;

        div()
            .id(SharedString::from(format!("node-{}", node.id)))
            .group(hover_group.clone())
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px(rect.w))
            .when(!grows, |this| this.h(px(rect.h)))
            .rounded(px(10. * zoom))
            .border_1()
            .border_color(if selected { cx.theme().primary } else { cx.theme().border })
            .bg(theme::card(cx))
            .shadow_sm()
            .when(!editing, |this| this.cursor_pointer())
            .child(Scaled::new(zoom, content.size_full().text_size(rems(0.95)).line_height(rems(1.5))))
            .children(measure)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if matches!(this.board.tool, Tool::Pen | Tool::Eraser) {
                        return; // the surface below draws or erases
                    }
                    cx.stop_propagation();
                    this.board.tool = Tool::Select;
                    let node = &node_for_down;
                    if this.board.editing.as_deref() == Some(node.id.as_str()) {
                        return; // the press is in the text being written
                    }
                    this.stop_note_edit(cx);
                    window.focus(&this.board.focus, cx);
                    this.board.selected = Some(Selected::Node(node.id.clone()));
                    if event.click_count >= 2 {
                        if this.grows(node) {
                            this.start_note_edit(node, window, cx);
                        } else if let Some(page_id) = node.page_id.clone().filter(|id| this.titles.contains_key(id)) {
                            cx.emit(PageEvent::Open(page_id));
                        }
                    } else if !this.read_only() {
                        this.board.drag =
                            Some(Drag::Node { id: node.id.clone(), start: event.position, dx: 0., dy: 0. });
                    }
                    cx.notify();
                }),
            )
            // The right edge of a selected note changes its width.
            .when(handles && selected && grows, |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right(px(-4.))
                        .w(px(8.))
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.board.drag =
                                    Some(Drag::Resize { id: resized.clone(), start: event.position, dw: 0. });
                                cx.notify();
                            }),
                        ),
                )
            })
            // The dot a connector is pulled out of.
            .when(handles, |this| {
                this.child(
                    div()
                        .absolute()
                        .right(px(-8.))
                        .top(px(rect.h / 2. - 8.))
                        .size(px(16.))
                        .rounded_full()
                        .border_2()
                        .border_color(cx.theme().background)
                        .bg(cx.theme().primary)
                        .cursor_crosshair()
                        .invisible()
                        .group_hover(hover_group, |style| style.visible())
                        .when(selected, |this| this.visible())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.board.drag = Some(Drag::Connect { from: from.clone(), at: event.position });
                                cx.notify();
                            }),
                        ),
                )
            })
    }

    fn render_note_editor(&self, _: &mut Context<Self>) -> AnyElement {
        self.note_editor.clone().into_any_element()
    }

    pub(crate) fn render_board(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        let (board, cards) = self.board_cards();
        let zoom = self.board.zoom;
        let read_only = self.read_only();
        self.board.bars.borrow_mut().clear();
        let rects: Vec<(Id, Rect)> = cards.iter().map(|n| (n.id.clone(), self.node_rect(n))).collect();
        let rect_of = |id: &str| rects.iter().find(|(node_id, _)| node_id == id).map(|(_, rect)| *rect);

        let mut curves = Vec::new();
        let mut chips = Vec::new();
        for edge in &board.edges {
            let (Some(from), Some(to)) = (rect_of(&edge.from), rect_of(&edge.to)) else { continue };
            let selected = self.board.selected == Some(Selected::Edge(edge.id.clone()));
            // A connector of its own colour keeps it when selected; its label shows the selection.
            let color = match edge.color.as_str() {
                "" if selected => cx.theme().primary,
                "" => cx.theme().muted_foreground,
                own => ink(own, cx),
            };
            let curve = Curve::between(from, to, color);
            curves.push(curve);

            // A connector's label sits on its middle. Without one there is a
            // dot, which is what selects the connector to label or delete it.
            let middle = curve.middle();
            let edge_for_down = edge.clone();
            let chip = div().absolute().left(px(middle.0)).top(px(middle.1)).child(
                div()
                    .absolute()
                    .left(px(-80. * zoom))
                    .top(px(-11. * zoom))
                    .w(px(160. * zoom))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("edge-{}", edge.id)))
                            .px(px(6. * zoom))
                            .rounded(px(6. * zoom))
                            .border_1()
                            .border_color(if selected { cx.theme().primary } else { cx.theme().border })
                            .bg(theme::canvas(cx))
                            .text_size(px(12. * zoom))
                            .text_color(if !edge.color.is_empty() {
                                color
                            } else if edge.label.is_empty() {
                                cx.theme().muted_foreground
                            } else {
                                cx.theme().foreground
                            })
                            .cursor_pointer()
                            .truncate()
                            .child(if edge.label.is_empty() { "•".to_owned() } else { edge.label.clone() })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    if this.board.tool != Tool::Select {
                                        return;
                                    }
                                    cx.stop_propagation();
                                    if this.read_only() {
                                        return;
                                    }
                                    this.stop_note_edit(cx);
                                    window.focus(&this.board.focus, cx);
                                    this.board.selected = Some(Selected::Edge(edge_for_down.id.clone()));
                                    if event.click_count >= 2 {
                                        this.prompt_label(edge_for_down.clone(), window, cx);
                                    }
                                    cx.notify();
                                }),
                            ),
                    ),
            );
            chips.push(chip);
        }
        if let Some(Drag::Connect { from, at }) = &self.board.drag
            && let Some(rect) = rect_of(from)
        {
            let pointer = self.surface_point(*at);
            let (start, out) = rect.anchor_towards(pointer);
            curves.push(Curve::new(start, out, pointer, (0., 0.), cx.theme().primary));
        }

        let bounds_cell = self.board.bounds.clone();
        let view = cx.entity().downgrade();
        let connectors = canvas(
            move |bounds, _, _| bounds_cell.set(bounds),
            move |bounds, _, window, _| {
                // A touch is offered here before it becomes a tap or a pan;
                // taking it makes it a card drag or a pen stroke.
                window.on_mouse_event(move |event: &TouchDragEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let taken = view.update(cx, |this, cx| this.board_touch_drag(event, window, cx)).unwrap_or(false);
                    if taken && event.phase == TouchPhase::Started {
                        window.prevent_default();
                    }
                });
                let origin = bounds.origin;
                let at = |(x, y): (f32, f32)| point(origin.x + px(x), origin.y + px(y));
                for curve in &curves {
                    let mut line = PathBuilder::stroke(px(1.5));
                    line.move_to(at(curve.from));
                    line.cubic_bezier_to(at(curve.to), at(curve.c1), at(curve.c2));
                    if let Ok(path) = line.build() {
                        window.paint_path(path, curve.color);
                    }
                    let (ux, uy) = curve.arrival();
                    let (size, half) = (10. * zoom.max(0.6), 4.5 * zoom.max(0.6));
                    let base = (curve.to.0 - ux * size, curve.to.1 - uy * size);
                    let mut head = PathBuilder::fill();
                    head.move_to(at(curve.to));
                    head.line_to(at((base.0 - uy * half, base.1 + ux * half)));
                    head.line_to(at((base.0 + uy * half, base.1 - ux * half)));
                    head.close();
                    if let Ok(path) = head.build() {
                        window.paint_path(path, curve.color);
                    }
                }
            },
        )
        .absolute()
        .size_full();

        // Drawings lie over the cards, like pen on paper.
        let pan = self.board.pan;
        let mut lines: Vec<(Vec<(f64, f64)>, f32, Hsla)> =
            board.strokes.iter().map(|s| (s.points.clone(), s.width as f32, ink(&s.color, cx))).collect();
        if let Some(Drag::Draw { points }) = &self.board.drag {
            let color = ink(PEN_COLORS[self.board.color.min(PEN_COLORS.len() - 1)], cx);
            lines.push((points.clone(), if self.board.thick { 6. } else { 2.5 }, color));
        }
        let drawings = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let origin = bounds.origin;
                for (points, width, color) in &lines {
                    let on_screen: Vec<Point<Pixels>> = points
                        .iter()
                        .map(|(x, y)| {
                            point(origin.x + px(*x as f32 * zoom + pan.0), origin.y + px(*y as f32 * zoom + pan.1))
                        })
                        .collect();
                    paint_line(&on_screen, px((width * zoom).max(1.)), *color, window);
                }
            },
        )
        .absolute()
        .size_full();

        let nodes: Vec<AnyElement> = cards.iter().map(|n| self.render_node(n, cx).into_any_element()).collect();
        let tools = self.render_tools(&board, &cards, cx).into_any_element();
        let zoom_bar = self.render_zoom(compact, cx).into_any_element();

        div()
            .id("board-surface")
            .track_focus(&self.board.focus)
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(theme::canvas(cx))
            .when(self.board.tool != Tool::Select && !read_only, |this| this.cursor_crosshair())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| this.board_key(event, window, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.board.focus, cx);
                    this.surface_pressed(event.position, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| this.board_pointer_moved(event, cx)))
            // Captured for the whole window, so a drag also ends when the
            // button is released over a card or outside the surface.
            // The middle button pans from anywhere, over cards too.
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                if event.button == MouseButton::Middle && this.board.bounds.get().contains(&event.position) {
                    cx.stop_propagation();
                    this.board.drag = Some(Drag::Pan { start: event.position, pan: this.board.pan, middle: true });
                    cx.notify();
                }
            }))
            .capture_any_mouse_up(cx.listener(|this, event: &MouseUpEvent, _, cx| {
                let middle = matches!(this.board.drag, Some(Drag::Pan { middle: true, .. }));
                let button = if middle { MouseButton::Middle } else { MouseButton::Left };
                if event.button == button && this.board.drag.is_some() {
                    this.board_pointer_released(event.position, cx);
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(20.));
                if event.modifiers.control || event.modifiers.platform {
                    let factor = if f(delta.y) > 0. { 1.1 } else { 1. / 1.1 };
                    let around = this.surface_point(event.position);
                    this.set_zoom(this.board.zoom * factor, around, cx);
                } else {
                    this.board.pan = (this.board.pan.0 + f(delta.x), this.board.pan.1 + f(delta.y));
                    cx.notify();
                }
            }))
            .on_pinch(cx.listener(|this, event: &PinchEvent, _, cx| {
                // Two fingers zoom; whatever the first of them began is dropped.
                this.board.drag = None;
                let around = this.surface_point(event.position);
                this.set_zoom(this.board.zoom * (1. + event.delta), around, cx);
            }))
            .child(connectors)
            .children(nodes)
            .children(chips)
            .child(drawings)
            .when(!self.loaded, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Loading…"),
                )
            })
            .child(zoom_bar)
            .child(tools)
    }
}

#[cfg(test)]
mod tests {
    use super::{Curve, Rect, near_line};

    fn close(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01
    }

    #[test]
    fn connectors_leave_from_the_facing_side() {
        let card = Rect { x: 100., y: 100., w: 200., h: 80. };
        // Something to the right: the right side's middle, heading right.
        assert_eq!(card.anchor_towards((500., 150.)), ((300., 140.), (1., 0.)));
        assert_eq!(card.anchor_towards((-50., 120.)), ((100., 140.), (-1., 0.)));
        // Something mostly below, even if a little to the side: the bottom.
        assert_eq!(card.anchor_towards((260., 400.)), ((200., 180.), (0., 1.)));
        assert_eq!(card.anchor_towards((200., -30.)), ((200., 100.), (0., -1.)));
    }

    #[test]
    fn a_connector_arrives_square_to_its_card() {
        let from = Rect { x: 0., y: 0., w: 100., h: 50. };
        let to = Rect { x: 400., y: 100., w: 100., h: 50. };
        let curve = Curve::between(from, to, Default::default());
        // The other card is mostly to the side: out of the right side, into the left.
        assert!(close(curve.from, (100., 25.)) && close(curve.to, (400., 125.)));
        assert!(close(curve.arrival(), (1., 0.)));
        let middle = curve.middle();
        assert!(middle.0 > 100. && middle.0 < 400. && middle.1 > 25. && middle.1 < 125.);
    }

    #[test]
    fn a_curve_is_found_along_its_length() {
        let curve = Curve::new((0., 0.), (1., 0.), (200., 0.), (-1., 0.), gpui_kit::Hsla::default());
        assert!(curve.passes_near((100., 5.), 8.));
        assert!(curve.passes_near((10., -6.), 8.));
        assert!(!curve.passes_near((100., 30.), 8.));
        assert_eq!(curve.point(0.), (0., 0.));
        assert_eq!(curve.point(1.), (200., 0.));
    }

    #[test]
    fn the_eraser_finds_lines_it_touches() {
        let line = [(0., 0.), (100., 0.), (100., 100.)];
        assert!(near_line(&line, (50., 4.), 5.));
        assert!(near_line(&line, (104., 60.), 5.));
        assert!(!near_line(&line, (50., 40.), 5.));
        // Past the end of the line is not on it.
        assert!(!near_line(&line, (-20., 0.), 5.));
        assert!(near_line(&[(10., 10.)], (12., 11.), 5.));
        assert!(!near_line(&[], (0., 0.), 5.));
    }
}
