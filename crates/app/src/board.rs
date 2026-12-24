//! The whiteboard of a page.
//!
//! The page's own note lies on it as the first card, followed by further
//! notes (markdown, like the page), cards for other pages, labelled
//! connectors between cards, and freehand lines. Everything lives in the page
//! document, so it syncs like the note and is visible to agents as relations.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use clown_core::comments::Anchor;
use clown_core::doc::{BODY_NODE, Stroke};
use clown_core::links::PAGE_SCHEME;
use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net;
use crate::page::{PageEvent, PageView};
use crate::rich::{self, Caret};
use crate::theme;
use crate::ui::{self, PagePicker, Picked, Scaled};

const BODY_W: f64 = 480.;
const NOTE_W: f64 = 360.;
const CARD_W: f64 = 240.;
const CARD_H: f64 = 52.;
const MIN_W: f64 = 180.;
/// Space between a note card's edge and its text, in rems (AFFiNE's inset).
const CARD_PAD: f32 = 1.5;
/// The scales a card can be given from the selection bar.
const SCALES: [f64; 7] = [0.5, 0.75, 1., 1.25, 1.5, 2., 3.];

/// The narrowest a card may be on the board: its content, laid out at the
/// card's scale, keeps `MIN_W` of width.
fn min_w(node: &BoardNode) -> f64 {
    MIN_W * node.scale
}

/// Where a card starts and how wide it is once its left or right edge has
/// been dragged by `dx` board units. The other edge stays where it was, also
/// when the card is as narrow as it gets.
fn resized(node: &BoardNode, left: bool, dx: f64) -> (f64, f64) {
    let old = node.w.max(min_w(node));
    let w = (if left { old - dx } else { old + dx }).max(min_w(node));
    (if left { node.x + old - w } else { node.x }, w)
}

/// The height of a card that does not follow its content (a page card).
fn fixed_h(node: &BoardNode) -> f64 {
    CARD_H * node.scale
}

/// A scale as the selection bar shows it, e.g. `125%`.
fn percent(scale: f64) -> String {
    format!("{}%", (scale * 100.).round())
}
/// The height assumed for a card that has not been laid out yet.
const UNMEASURED_H: f32 = 120.;
const MIN_ZOOM: f32 = 0.2;
const MAX_ZOOM: f32 = 3.;
/// How far from a connector, on screen, a click or a tap still selects it.
const EDGE_REACH_MOUSE: f32 = 8.;
const EDGE_REACH_TOUCH: f32 = 22.;
/// How far in from a selected card's edges a touch still counts as being on
/// the connector dot of that side.
const TOUCH_DOT_REACH: f32 = 36.;
/// How close, in screen pixels, the eraser has to pass to a line to remove it.
const ERASER_REACH: f32 = 10.;
/// How close, in screen pixels, a connector being pulled has to come to the
/// middle of a side of a card to hold on to that side.
const SIDE_REACH: f32 = 22.;

/// The sides of a card a connector can be attached to.
const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];
/// The widest a connector's label gets before its words wrap, in board units.
const LABEL_MAX_W: f32 = 280.;
/// How close, in screen pixels, something being moved has to come to lining
/// up with another card to snap to it, and how far it has to be moved first,
/// so that a click with an unsteady hand does not move it.
const SNAP_REACH: f32 = 6.;
const SNAP_AFTER: f32 = 4.;

/// How close, in screen pixels, a press has to be to the end of the selected
/// connector to take hold of that end.
const END_REACH_MOUSE: f32 = 9.;
const END_REACH_TOUCH: f32 = 24.;

/// How far a duplicate lands from what it copies, in board units.
const DUPLICATE_OFFSET: f64 = 32.;

/// What was last copied from a whiteboard, and the text that went on the
/// system clipboard for it. Pasting that same text brings back these, with
/// their connectors and drawings; any other text becomes a note.
#[derive(Clone)]
struct Copied {
    text: String,
    nodes: Vec<BoardNode>,
    edges: Vec<BoardEdge>,
    strokes: Vec<Stroke>,
    /// The heights of the notes as they were laid out, by id.
    heights: HashMap<Id, f32>,
}

thread_local! {
    /// Shared by every page in the app, so cards can go from one board to another.
    static COPIED: RefCell<Option<Copied>> = const { RefCell::new(None) };
}

/// The rectangle around a drawing, as thick as its line.
fn stroke_rect(stroke: &Stroke) -> Option<Rect> {
    let first = *stroke.points.first()?;
    let (low, high) = stroke.points.iter().fold((first, first), |(low, high), point| {
        ((low.0.min(point.0), low.1.min(point.1)), (high.0.max(point.0), high.1.max(point.1)))
    });
    let corners = Rect::spanning((low.0 as f32, low.1 as f32), (high.0 as f32, high.1 as f32));
    Some(corners.grown(stroke.width as f32 / 2.))
}

/// A line, in board coordinates, along which something being moved lines up
/// with other cards. It reaches over all of them.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Guide {
    upright: bool,
    /// Its x when upright, or else its y.
    at: f32,
    from: f32,
    to: f32,
}

/// How far `moving` has to go to line up with the nearest of `others` within
/// `reach`, across and down each on its own, and the lines it is then on.
/// Edges line up with edges, and middles with middles.
fn snapped(moving: Rect, others: &[Rect], reach: f32) -> ((f32, f32), Vec<Guide>) {
    // Where a card starts and ends, across or down.
    let span = |r: Rect, across: bool| if across { (r.x, r.x + r.w) } else { (r.y, r.y + r.h) };
    let pairs = |(a, b): (f32, f32), (c, d): (f32, f32)| [(a, c), (a, d), (b, c), (b, d), ((a + b) / 2., (c + d) / 2.)];
    let nearest = |across: bool| {
        others
            .iter()
            .flat_map(|other| pairs(span(moving, across), span(*other, across)))
            .map(|(own, line)| line - own)
            .filter(|by| by.abs() <= reach)
            .min_by(|a, b| a.abs().total_cmp(&b.abs()))
            .unwrap_or(0.)
    };
    let (dx, dy) = (nearest(true), nearest(false));
    let placed = Rect { x: moving.x + dx, y: moving.y + dy, ..moving };
    let mut guides: Vec<Guide> = Vec::new();
    for upright in [true, false] {
        for other in others {
            let (own_from, own_to) = span(placed, !upright);
            let (from, to) = span(*other, !upright);
            let (from, to) = (from.min(own_from), to.max(own_to));
            let lined_up: Vec<f32> = pairs(span(placed, upright), span(*other, upright))
                .into_iter()
                .filter(|(own, line)| (own - line).abs() <= 0.1)
                .map(|(own, _)| own)
                .collect();
            // With both edges in line the middles are too: a line through
            // the text of both cards would say nothing more.
            for own in lined_up.into_iter().take(2) {
                match guides.iter_mut().find(|g| g.upright == upright && (g.at - own).abs() < 0.1) {
                    Some(guide) => (guide.from, guide.to) = (guide.from.min(from), guide.to.max(to)),
                    None => guides.push(Guide { upright, at: own, from, to }),
                }
            }
        }
    }
    ((dx, dy), guides)
}

/// Where pasted things go.
#[derive(Clone, Copy)]
enum Placement {
    /// Centred on this board point.
    At((f64, f64)),
    /// Moved by this much from where they were copied.
    By((f64, f64)),
}

/// Pen colours. The first, empty, is the reader's text colour, which stays
/// visible in light and dark themes alike.
const PEN_COLORS: [&str; 7] = ["", "#e5484d", "#f76b15", "#ffc53d", "#30a46c", "#0090ff", "#8e4ec6"];

/// Unlike the selection's colour, so the lines stand out from selected cards.
const GUIDE_COLOR: &str = "#e5484d";

#[derive(Clone, PartialEq)]
enum Selected {
    Node(Id),
    Edge(Id),
    Stroke(Id),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Select,
    /// Dragging anywhere moves the surface.
    Hand,
    /// The next click on the surface puts a new note there.
    Note,
    Pen,
    Eraser,
}

enum Drag {
    /// Moving the whole surface, with the left button or a finger, or with
    /// the middle button over anything.
    Pan { start: Point<Pixels>, pan: (f32, f32), middle: bool },
    /// Moving the selected cards and drawings together; the document is
    /// updated when the button is released. `guides` show what it has
    /// snapped to on the way.
    Move { start: Point<Pixels>, dx: f32, dy: f32, guides: Vec<Guide> },
    /// Drawing a rectangle on the surface to select what it touches.
    /// `kept` was selected before and stays selected (with Shift).
    Area { start: Point<Pixels>, at: Point<Pixels>, kept: Vec<Selected> },
    /// Changing a card's width by its left or right edge, which is `dx`
    /// screen pixels from where it was; the other edge stays in place.
    Resize { id: Id, left: bool, start: Point<Pixels>, dx: f32 },
    /// Pulling a connector out of one side of a card towards the pointer.
    Connect { from: Id, side: &'static str, at: Point<Pixels> },
    /// Moving one end of a connector to another card or side: its `to`
    /// end, or else its `from` end.
    MoveEnd { edge: Id, to_end: bool, at: Point<Pixels> },
    /// Drawing a line; points are board coordinates.
    Draw { points: Vec<(f64, f64)> },
    Erase,
}

pub struct BoardUi {
    pan: (f32, f32),
    zoom: f32,
    selected: Vec<Selected>,
    drag: Option<Drag>,
    /// Space is held: dragging moves the surface whatever the tool.
    space: bool,
    /// Where the mouse was last seen over the surface: pastes go there.
    pointer: Option<Point<Pixels>>,
    /// Whether the mouse is over the surface now, for showing it to others.
    pointing: bool,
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
            selected: Vec::new(),
            drag: None,
            space: false,
            pointer: None,
            pointing: false,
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

    fn select(&mut self, item: Option<Selected>) {
        self.selected = item.into_iter().collect();
    }

    fn is_selected(&self, item: &Selected) -> bool {
        self.selected.contains(item)
    }

    /// The one thing selected, if just one is.
    fn only(&self) -> Option<&Selected> {
        match self.selected.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }

    fn node_selected(&self, id: &str) -> bool {
        self.selected.iter().any(|item| matches!(item, Selected::Node(node) if node == id))
    }

    fn stroke_selected(&self, id: &str) -> bool {
        self.selected.iter().any(|item| matches!(item, Selected::Stroke(stroke) if stroke == id))
    }

    /// How far the selection is being moved, on screen.
    fn moving(&self) -> (f32, f32) {
        match self.drag {
            Some(Drag::Move { dx, dy, .. }) => (dx, dy),
            _ => (0., 0.),
        }
    }

    /// Whether a drag on anything moves the surface.
    fn panning(&self) -> bool {
        self.tool == Tool::Hand || self.space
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

    fn intersects(self, other: Rect) -> bool {
        self.x <= other.x + other.w && other.x <= self.x + self.w && self.y <= other.y + other.h && other.y <= self.y + self.h
    }

    fn grown(self, by: f32) -> Rect {
        Rect { x: self.x - by, y: self.y - by, w: self.w + 2. * by, h: self.h + 2. * by }
    }

    /// The rectangle around both.
    fn with(self, other: Rect) -> Rect {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        let (right, bottom) = ((self.x + self.w).max(other.x + other.w), (self.y + self.h).max(other.y + other.h));
        Rect { x, y, w: right - x, h: bottom - y }
    }

    /// The rectangle with corners `a` and `b`.
    fn spanning(a: (f32, f32), b: (f32, f32)) -> Rect {
        Rect { x: a.0.min(b.0), y: a.1.min(b.1), w: (a.0 - b.0).abs(), h: (a.1 - b.1).abs() }
    }

    /// The middle of one side and that side's outward direction; `None`
    /// for an empty or unknown side.
    fn side(self, side: &str) -> Option<((f32, f32), (f32, f32))> {
        let (cx, cy) = self.center();
        Some(match side {
            "top" => ((cx, self.y), (0., -1.)),
            "right" => ((self.x + self.w, cy), (1., 0.)),
            "bottom" => ((cx, self.y + self.h), (0., 1.)),
            "left" => ((self.x, cy), (-1., 0.)),
            _ => return None,
        })
    }

    /// The side whose middle is within `reach` of `at`, the nearest if several are.
    fn side_near(self, at: (f32, f32), reach: f32) -> Option<&'static str> {
        SIDES
            .iter()
            .filter_map(|side| {
                let ((x, y), _) = self.side(side)?;
                let distance = ((x - at.0).powi(2) + (y - at.1).powi(2)).sqrt();
                (distance <= reach).then_some((*side, distance))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(side, _)| side)
    }

    /// The side a finger at `at`, inside the card, is close to: within
    /// `reach` of it, but no further in than a third of the card.
    fn side_touched(self, at: (f32, f32), reach: f32) -> Option<&'static str> {
        let (across, down) = (reach.min(self.w / 3.), reach.min(self.h / 3.));
        [
            ("top", at.1 - self.y, down),
            ("right", self.x + self.w - at.0, across),
            ("bottom", self.y + self.h - at.1, down),
            ("left", at.0 - self.x, across),
        ]
        .into_iter()
        .filter(|(_, distance, reach)| *distance <= *reach)
        .min_by(|a, b| (a.1 / a.2).total_cmp(&(b.1 / b.2)))
        .map(|(side, ..)| side)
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
    /// A connector between two cards, attached to the sides given, or
    /// where a side is empty to the side facing the other end.
    fn between(from: Rect, from_side: &str, to: Rect, to_side: &str, color: Hsla) -> Self {
        let (fixed_start, fixed_end) = (from.side(from_side), to.side(to_side));
        let (start, out) = fixed_start.unwrap_or_else(|| from.anchor_towards(fixed_end.map_or(to.center(), |end| end.0)));
        let (end, into) = fixed_end.unwrap_or_else(|| to.anchor_towards(fixed_start.map_or(from.center(), |start| start.0)));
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

/// Half the width and height of a connector's label on screen, roughly as
/// it is laid out: up to [`LABEL_MAX_W`] wide, then wrapped.
fn label_half_size(label: &str, zoom: f32) -> (f32, f32) {
    let text = label.chars().count().max(1) as f32 * 6.6;
    let inner = LABEL_MAX_W - 14.;
    let lines = (text / inner).ceil().max(1.);
    ((text.min(inner) + 14.) / 2. * zoom, (lines * 16. + 6.) / 2. * zoom)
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

/// Takes what the browser pastes while the board has the focus. It takes
/// no typing, so a phone does not bring up its keyboard for it.
#[cfg(target_family = "wasm")]
struct BoardPaste(WeakEntity<PageView>);

#[cfg(target_family = "wasm")]
impl InputHandler for BoardPaste {
    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut App) -> Option<UTF16Selection> {
        None
    }

    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<std::ops::Range<usize>> {
        None
    }

    fn text_for_range(
        &mut self,
        _: std::ops::Range<usize>,
        _: &mut Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(&mut self, _: Option<std::ops::Range<usize>>, _: &str, _: &mut Window, _: &mut App) {}

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        _: &str,
        _: Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {}

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut App) {
        let _ = self.0.update(cx, |this, cx| this.board_paste(item, window, cx));
    }

    fn bounds_for_range(&mut self, _: std::ops::Range<usize>, _: &mut Window, _: &mut App) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut App) -> Option<usize> {
        None
    }

    fn accepts_text_input(&mut self, _: &mut Window, _: &mut App) -> bool {
        false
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
    pub(crate) fn board_cards(&self) -> (Board, Vec<BoardNode>) {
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
            scale: 1.0,
        });
        let mut cards = vec![body.clone()];
        cards.extend(board.nodes.iter().filter(|node| node.id != body.id).cloned());
        (board, cards)
    }

    fn node_rect(&self, node: &BoardNode) -> Rect {
        let (zoom, (pan_x, pan_y)) = (self.board.zoom, self.board.pan);
        let (mut x, mut y) = (node.x as f32 * zoom + pan_x, node.y as f32 * zoom + pan_y);
        let mut w = node.w.max(min_w(node)) as f32;
        match &self.board.drag {
            Some(Drag::Move { dx, dy, .. }) if self.board.node_selected(&node.id) => {
                x += dx;
                y += dy;
            }
            Some(Drag::Resize { id, left, dx, .. }) if *id == node.id => {
                let (new_x, new_w) = resized(node, *left, (dx / zoom) as f64);
                x = new_x as f32 * zoom + pan_x;
                w = new_w as f32;
            }
            _ => {}
        }
        Rect { x, y, w: w * zoom, h: self.node_height(node) * zoom }
    }

    /// Where a card lies in board coordinates, whatever is being dragged.
    fn card_rect(&self, node: &BoardNode) -> Rect {
        Rect { x: node.x as f32, y: node.y as f32, w: node.w.max(min_w(node)) as f32, h: self.node_height(node) }
    }

    /// How tall a card is, in board units.
    fn node_height(&self, node: &BoardNode) -> f32 {
        if self.grows(node) {
            self.board.heights.borrow().get(&node.id).copied().unwrap_or(UNMEASURED_H)
        } else {
            fixed_h(node) as f32
        }
    }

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
                let Some(curve) = self.edge_curve(edge, &rect_of, Hsla::default()) else { return false };
                let middle = curve.middle();
                // Roughly the label's size, as it is drawn on the middle.
                let (half_width, half_height) = label_half_size(&edge.label, zoom);
                let on_label = (at.0 - middle.0).abs() <= half_width.max(reach)
                    && (at.1 - middle.1).abs() <= half_height.max(reach);
                on_label || line && curve.passes_near(at, reach)
            })
            .map(|edge| edge.id.clone())
    }

    /// A connector's curve as it is drawn. While one of its ends is being
    /// moved, that end follows the pointer, or lies where it would join
    /// the card under the pointer.
    fn edge_curve(&self, edge: &BoardEdge, rect_of: &dyn Fn(&str) -> Option<Rect>, color: Hsla) -> Option<Curve> {
        let (from, to) = (rect_of(&edge.from)?, rect_of(&edge.to)?);
        let Some(Drag::MoveEnd { edge: moving, to_end, at }) = &self.board.drag else {
            return Some(Curve::between(from, &edge.from_side, to, &edge.to_side, color));
        };
        if *moving != edge.id {
            return Some(Curve::between(from, &edge.from_side, to, &edge.to_side, color));
        }
        let pointer = self.surface_point(*at);
        let (fixed_id, fixed, fixed_side) =
            if *to_end { (&edge.from, from, &edge.from_side) } else { (&edge.to, to, &edge.to_side) };
        Some(match self.connect_target(fixed_id, pointer) {
            Some((_, target, side)) if *to_end => Curve::between(fixed, fixed_side, target, side, color),
            Some((_, target, side)) => Curve::between(target, side, fixed, fixed_side, color),
            None => {
                let (end, out) = fixed.side(fixed_side).unwrap_or_else(|| fixed.anchor_towards(pointer));
                if *to_end {
                    Curve::new(end, out, pointer, (0., 0.), color)
                } else {
                    Curve::new(pointer, (0., 0.), end, out, color)
                }
            }
        })
    }

    /// The end of the selected connector within `reach` of a point on
    /// screen: whether it is its `to` end, if there is one.
    fn selected_edge_end(&self, position: Point<Pixels>, reach: f32) -> Option<(Id, bool)> {
        let Some(Selected::Edge(id)) = self.board.only() else { return None };
        let (board, cards) = self.board_cards();
        let edge = board.edges.iter().find(|edge| edge.id == *id)?;
        let rect_of = |id: &str| cards.iter().find(|n| n.id == id).map(|n| self.node_rect(n));
        let curve = self.edge_curve(edge, &rect_of, Hsla::default())?;
        let at = self.surface_point(position);
        let distance = |p: (f32, f32)| ((p.0 - at.0).powi(2) + (p.1 - at.1).powi(2)).sqrt();
        let (to, from) = (distance(curve.to), distance(curve.from));
        if to.min(from) > reach {
            return None;
        }
        Some((id.clone(), to <= from))
    }

    /// The drawing at a point on screen, the topmost when several are.
    fn stroke_at(&self, position: Point<Pixels>, reach: f32) -> Option<Id> {
        let at = self.board_point(position);
        let reach = (reach / self.board.zoom) as f64;
        self.doc
            .board()
            .strokes
            .into_iter()
            .rev()
            .find(|stroke| near_line(&stroke.points, at, reach + stroke.width / 2.))
            .map(|stroke| stroke.id)
    }

    /// Everything on the board that touches `area` (surface coordinates):
    /// cards, drawings, and connectors whose middle is inside it.
    fn items_in(&self, area: Rect) -> Vec<Selected> {
        let (board, cards) = self.board_cards();
        let (zoom, (pan_x, pan_y)) = (self.board.zoom, self.board.pan);
        let rect_of = |id: &str| cards.iter().find(|n| n.id == id).map(|n| self.node_rect(n));
        let mut items: Vec<Selected> = cards
            .iter()
            .filter(|node| self.node_rect(node).intersects(area))
            .map(|node| Selected::Node(node.id.clone()))
            .collect();
        items.extend(
            board
                .edges
                .iter()
                .filter(|edge| {
                    let (Some(from), Some(to)) = (rect_of(&edge.from), rect_of(&edge.to)) else { return false };
                    area.contains(Curve::between(from, &edge.from_side, to, &edge.to_side, Hsla::default()).middle())
                })
                .map(|edge| Selected::Edge(edge.id.clone())),
        );
        items.extend(
            board
                .strokes
                .iter()
                .filter(|stroke| {
                    let on_screen = |(x, y): (f64, f64)| (x as f32 * zoom + pan_x, y as f32 * zoom + pan_y);
                    stroke.points.iter().any(|point| area.contains(on_screen(*point)))
                        || stroke.points.windows(2).any(|pair| {
                            // A long straight stretch can cross the area without a point in it.
                            let (a, b) = (on_screen(pair[0]), on_screen(pair[1]));
                            (1..8).any(|step| {
                                let t = step as f32 / 8.;
                                area.contains((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t))
                            })
                        })
                })
                .map(|stroke| Selected::Stroke(stroke.id.clone())),
        );
        items
    }

    /// Pointer position relative to the surface's corner.
    fn surface_point(&self, position: Point<Pixels>) -> (f32, f32) {
        let origin = self.board.bounds.get().origin;
        (f(position.x - origin.x), f(position.y - origin.y))
    }

    /// Pointer position in board coordinates.
    pub(crate) fn board_point(&self, position: Point<Pixels>) -> (f64, f64) {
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
        // Each change to the board is undone on its own, and as a whole,
        // however many cards, connectors and drawings it touches.
        self.undo_as_one(|this| {
            if let Err(error) = change(&this.doc) {
                log::error!("whiteboard change failed: {error}");
            }
        });
        self.flush(cx);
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
            scale: 1.0,
        };
        self.board.tool = Tool::Select;
        self.board.select(Some(Selected::Node(node.id.clone())));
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

    /// Removes everything selected, in one step to undo. The page's own
    /// note belongs to the page and cannot be removed from its board; it
    /// stays selected.
    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        let (board, cards) = self.board_cards();
        let mut nodes = Vec::new();
        let (mut edges, mut strokes, mut kept) = (Vec::new(), Vec::new(), Vec::new());
        for item in std::mem::take(&mut self.board.selected) {
            match item {
                Selected::Node(id) => match cards.iter().find(|node| node.id == id) {
                    Some(node) if self.is_body(node) => kept.push(Selected::Node(id)),
                    Some(_) => nodes.push(id),
                    None => {}
                },
                Selected::Edge(id) if board.edges.iter().any(|edge| edge.id == id) => edges.push(id),
                Selected::Stroke(id) if board.strokes.iter().any(|stroke| stroke.id == id) => strokes.push(id),
                _ => {}
            }
        }
        self.board.selected = kept;
        // A card takes its connectors with it.
        edges.retain(|id| {
            board.edges.iter().any(|edge| &edge.id == id && !nodes.contains(&edge.from) && !nodes.contains(&edge.to))
        });
        if nodes.is_empty() && edges.is_empty() && strokes.is_empty() {
            cx.notify();
            return;
        }
        for id in &nodes {
            self.board.heights.borrow_mut().remove(id);
        }
        self.change_board(cx, |doc| {
            nodes.iter().try_for_each(|id| doc.remove_node(id))?;
            edges.iter().try_for_each(|id| doc.remove_edge(id))?;
            strokes.iter().try_for_each(|id| doc.remove_stroke(id))
        });
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        let (board, cards) = self.board_cards();
        self.board.selected = cards.into_iter().map(|node| Selected::Node(node.id)).collect();
        self.board.selected.extend(board.edges.into_iter().map(|edge| Selected::Edge(edge.id)));
        self.board.selected.extend(board.strokes.into_iter().map(|stroke| Selected::Stroke(stroke.id)));
        cx.notify();
    }

    /// Moves the selected cards and drawings by `(dx, dy)` on screen.
    fn move_selected(&mut self, dx: f32, dy: f32, cx: &mut Context<Self>) {
        if dx == 0. && dy == 0. {
            return;
        }
        let (dx, dy) = (dx as f64 / self.board.zoom as f64, dy as f64 / self.board.zoom as f64);
        let (board, cards) = self.board_cards();
        let nodes: Vec<BoardNode> = cards
            .into_iter()
            .filter(|node| self.board.node_selected(&node.id))
            .map(|mut node| {
                node.x += dx;
                node.y += dy;
                node
            })
            .collect();
        let strokes: Vec<Stroke> = board
            .strokes
            .into_iter()
            .filter(|stroke| self.board.stroke_selected(&stroke.id))
            .map(|mut stroke| {
                stroke.points.iter_mut().for_each(|point| *point = (point.0 + dx, point.1 + dy));
                stroke
            })
            .collect();
        if nodes.is_empty() && strokes.is_empty() {
            return;
        }
        self.change_board(cx, |doc| {
            nodes.iter().try_for_each(|node| doc.put_node(node))?;
            strokes.iter().try_for_each(|stroke| doc.put_stroke(stroke))
        });
    }

    /// Where the selection goes when it is dragged by `(dx, dy)` on screen:
    /// a little further if that lines it up with a card in view.
    fn snap_move(&self, (dx, dy): (f32, f32)) -> ((f32, f32), Vec<Guide>) {
        let zoom = self.board.zoom;
        let (board, cards) = self.board_cards();
        let size = self.board.bounds.get().size;
        let view = Rect { x: 0., y: 0., w: f(size.width), h: f(size.height) };
        let (moved, others): (Vec<&BoardNode>, Vec<&BoardNode>) =
            cards.iter().partition(|node| self.board.node_selected(&node.id));
        let others: Vec<Rect> = others
            .into_iter()
            .filter(|node| self.node_rect(node).intersects(view))
            .map(|node| self.card_rect(node))
            .collect();
        // The selection moves as one, so it is what surrounds it that snaps.
        let strokes = board.strokes.iter().filter(|stroke| self.board.stroke_selected(&stroke.id)).filter_map(stroke_rect);
        let Some(around) = moved.into_iter().map(|node| self.card_rect(node)).chain(strokes).reduce(Rect::with) else {
            return ((dx, dy), Vec::new());
        };
        let moving = Rect { x: around.x + dx / zoom, y: around.y + dy / zoom, ..around };
        let ((by_x, by_y), guides) = snapped(moving, &others, SNAP_REACH / zoom);
        ((dx + by_x * zoom, dy + by_y * zoom), guides)
    }

    /// A press on something that can be selected. With Shift it is added
    /// to the selection, or taken out of it; otherwise it becomes the
    /// selection unless it is already part of it. Then dragging moves the
    /// whole selection.
    fn press_item(&mut self, item: Selected, position: Point<Pixels>, add: bool, cx: &mut Context<Self>) {
        if add {
            if let Some(ix) = self.board.selected.iter().position(|selected| *selected == item) {
                self.board.selected.remove(ix);
                cx.notify();
                return;
            }
            self.board.selected.push(item);
        } else if !self.board.is_selected(&item) {
            self.board.select(Some(item));
        }
        if !self.read_only() {
            self.board.drag = Some(Drag::Move { start: position, dx: 0., dy: 0., guides: Vec::new() });
        }
        cx.notify();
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
        self.board.select(Some(Selected::Node(node.id.clone())));
        let _ = end;
        let page = self.is_body(node).then(|| self.page.id.clone());
        self.note_editor.update(cx, |editor, cx| {
            editor.page = page;
            editor.set_markdown(&text, Caret::Keep, cx);
            editor.focus_end(window, cx);
        });
        self.show_peers(cx);
        self.show_threads(cx);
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
            self.board.selected.retain(|item| *item != Selected::Node(id.clone()));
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
            self.board.selected.clear();
        }
        cx.notify();
    }

    /// A press on the surface itself, not on a card. `add` is whether Shift
    /// (or the platform key) was held, which adds to the selection.
    fn surface_pressed(&mut self, position: Point<Pixels>, add: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.board.tool == Tool::Note && !self.read_only() {
            self.add_note(position, window, cx);
            return;
        }
        self.stop_note_edit(cx);
        let pan = Drag::Pan { start: position, pan: self.board.pan, middle: false };
        self.board.drag = Some(match self.board.tool {
            _ if self.board.panning() => pan,
            Tool::Pen if !self.read_only() => Drag::Draw { points: vec![self.board_point(position)] },
            Tool::Eraser if !self.read_only() => {
                self.erase_at(position, cx);
                Drag::Erase
            }
            Tool::Select if !self.read_only() => {
                // The ends of the selected connector can be taken to another card.
                if let Some((edge, to_end)) = self.selected_edge_end(position, END_REACH_MOUSE) {
                    self.board.drag = Some(Drag::MoveEnd { edge, to_end, at: position });
                    cx.notify();
                    return;
                }
                if let Some(id) = self.stroke_at(position, EDGE_REACH_MOUSE) {
                    self.press_item(Selected::Stroke(id), position, add, cx);
                    return;
                }
                if let Some(id) = self.edge_at(position, EDGE_REACH_MOUSE, true) {
                    self.press_item(Selected::Edge(id), position, add, cx);
                    // A connector moves with its cards, not on its own.
                    self.board.drag = None;
                    return;
                }
                // Dragging on the empty surface selects what the drawn
                // rectangle touches.
                let kept = if add { self.board.selected.clone() } else { Vec::new() };
                self.board.selected = kept.clone();
                Drag::Area { start: position, at: position, kept }
            }
            _ => {
                self.board.selected.clear();
                pan
            }
        });
        cx.notify();
    }

    /// Follows the pointer with whatever is being dragged. Cards and
    /// drawings snap into line with other cards if `snap` is set.
    fn drag_to(&mut self, position: Point<Pixels>, snap: bool, cx: &mut Context<Self>) {
        if let Some(Drag::Move { start, .. }) = self.board.drag {
            let by = (f(position.x - start.x), f(position.y - start.y));
            let far_enough = by.0.abs().max(by.1.abs()) >= SNAP_AFTER;
            let ((dx, dy), guides) = if snap && far_enough { self.snap_move(by) } else { (by, Vec::new()) };
            self.board.drag = Some(Drag::Move { start, dx, dy, guides });
            cx.notify();
            return;
        }
        let at = self.board_point(position);
        let zoom = self.board.zoom as f64;
        match self.board.drag.as_mut() {
            Some(Drag::Pan { start, pan, .. }) => {
                self.board.pan = (pan.0 + f(position.x - start.x), pan.1 + f(position.y - start.y));
            }
            Some(Drag::Area { start, at, kept }) => {
                *at = position;
                let (start, kept) = (*start, kept.clone());
                let area = Rect::spanning(self.surface_point(start), self.surface_point(position));
                let mut selected = kept;
                for item in self.items_in(area) {
                    if !selected.contains(&item) {
                        selected.push(item);
                    }
                }
                self.board.selected = selected;
            }
            Some(Drag::Resize { start, dx, .. }) => *dx = f(position.x - start.x),
            Some(Drag::Connect { at, .. } | Drag::MoveEnd { at, .. }) => *at = position,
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
            Some(Drag::Move { .. }) | None => return,
        }
        cx.notify();
    }

    /// The card being written in, and whether it is the page's own note.
    pub(crate) fn edited_card(&self) -> Option<(Id, bool)> {
        let id = self.board.editing.clone()?;
        let is_body = self.board_cards().1.first().is_some_and(|body| body.id == id);
        Some((id, is_body))
    }

    /// Selects a card and brings it into view.
    pub(crate) fn show_card(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(node) = self.board_cards().1.into_iter().find(|node| node.id == id) else { return };
        self.board.select(Some(Selected::Node(id.to_owned())));
        let (rect, size) = (self.node_rect(&node), self.board.bounds.get().size);
        let (width, height) = (f(size.width), f(size.height));
        // Its top left corner is what must be seen; a large card has more.
        let seen = rect.x >= 0. && rect.y >= 0. && rect.x < width * 0.8 && rect.y < height * 0.6;
        if !seen && width > 0. {
            let x = ((width - rect.w) / 2.).max(24.);
            let y = ((height - rect.h) / 2.).max(48.);
            self.board.pan = (self.board.pan.0 + x - rect.x, self.board.pan.1 + y - rect.y);
        }
        cx.notify();
    }

    /// How many open threads there are about a card, to open them from.
    fn render_card_threads(&self, id: &str, rect: Rect, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let threads = self.card_threads.get(id)?;
        let first = threads.first().clone();
        Some(
            h_flex()
                .id(SharedString::from(format!("card-comments-{id}")))
                .absolute()
                .left(px(rect.x + rect.w - 26.))
                .top(px(rect.y - 10.))
                .h(px(20.))
                .px(px(6.))
                .gap(px(3.))
                .rounded_full()
                .bg(cx.theme().primary)
                .text_color(cx.theme().primary_foreground)
                .text_size(px(11.))
                .cursor_pointer()
                .child(Icon::new(Lucide::MessageSquare).xsmall())
                .child(threads.count.to_string())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_thread(&first, cx);
                    }),
                ),
        )
    }

    /// Where the pointer is on the board and what is selected there. A
    /// finger does not point at anything between touches.
    pub(crate) fn board_spot(&self) -> (Option<(f64, f64)>, Vec<Id>) {
        let pointing = self.board.pointing && !cfg!(target_os = "android");
        // To a tenth of a unit, which is finer than anyone can see.
        let round = |v: f64| (v * 10.).round() / 10.;
        let pointer = self.board.pointer.filter(|_| pointing).map(|at| self.board_point(at));
        let selected = self.board.selected.iter().map(|item| match item {
            Selected::Node(id) | Selected::Edge(id) | Selected::Stroke(id) => id.clone(),
        });
        (pointer.map(|(x, y)| (round(x), round(y))), selected.collect())
    }

    /// What the others have selected, each with the colour of who has it.
    fn peer_selections(&self, body: &str, cx: &App) -> Vec<(Id, Hsla)> {
        let mut items = Vec::new();
        for peer in self.peers.shown(net::now_ms()) {
            let color = theme::person(&peer.viewer.id, cx);
            items.extend(self.peer_items(&peer.at, body).0.into_iter().map(|id| (id, color)));
        }
        items
    }

    /// The others on the board: outlines round what they have selected, and
    /// their pointers. It takes no part in what the mouse does.
    fn render_peers(&self, rects: &[(Id, Rect)], body: &str, cx: &App) -> Vec<AnyElement> {
        let now = net::now_ms();
        let zoom = self.board.zoom;
        let name_tag = |name: &str, color: Hsla| {
            div()
                .absolute()
                .px(px(5.))
                .rounded(px(4.))
                .bg(theme::person_back(color))
                .text_size(px(11.))
                .line_height(px(16.))
                .text_color(gpui_kit::white())
                .whitespace_nowrap()
                .child(name.to_owned())
        };
        let mut drawn = Vec::new();
        for peer in self.peers.shown(now) {
            let color = theme::person(&peer.viewer.id, cx);
            let (items, writing) = self.peer_items(&peer.at, body);
            for (_, rect) in rects.iter().filter(|(id, _)| items.contains(id)) {
                drawn.push(
                    div()
                        .absolute()
                        .left(px(rect.x - 3.))
                        .top(px(rect.y - 3.))
                        .w(px(rect.w + 6.))
                        .h(px(rect.h + 6.))
                        .rounded(px(10. * zoom + 3.))
                        .border_2()
                        .border_color(color)
                        .when(writing, |this| this.child(name_tag(&peer.viewer.name, color).left(px(6.)).top(px(-19.))))
                        .into_any_element(),
                );
            }
            if let Some((x, y)) = peer.pointer(now) {
                let (x, y) = (x as f32 * zoom + self.board.pan.0, y as f32 * zoom + self.board.pan.1);
                let arrow = canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let at = |x: f32, y: f32| bounds.origin + point(px(x), px(y));
                        let mut arrow = PathBuilder::fill();
                        arrow.move_to(at(0., 0.));
                        arrow.line_to(at(4.5, 15.));
                        arrow.line_to(at(7.5, 8.));
                        arrow.line_to(at(14.5, 5.));
                        arrow.close();
                        if let Ok(path) = arrow.build() {
                            window.paint_path(path, color);
                        }
                    },
                );
                drawn.push(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .child(arrow.size(px(16.)))
                        .child(name_tag(&peer.viewer.name, color).left(px(11.)).top(px(14.)))
                        .into_any_element(),
                );
            }
        }
        drawn
    }

    fn board_pointer_moved(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.board.pointer = Some(event.position);
        self.board.pointing = true;
        self.tell_cursor(window, cx);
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
        // Held down, Ctrl lets things be put anywhere.
        let snap = !(event.modifiers.control || event.modifiers.platform);
        self.drag_to(event.position, snap, cx);
    }

    /// The card a connector being pulled out of `from` would join if let go
    /// at `pointer` (surface coordinates), and the side of it, if the
    /// pointer is on the middle of one. Its sides' dots stick out of it a
    /// little, and count as on it.
    fn connect_target(&self, from: &str, pointer: (f32, f32)) -> Option<(BoardNode, Rect, &'static str)> {
        let (_, cards) = self.board_cards();
        let target = cards.into_iter().rev().find(|n| n.id != from && self.node_rect(n).grown(10.).contains(pointer))?;
        let rect = self.node_rect(&target);
        let side = rect.side_near(pointer, SIDE_REACH).unwrap_or("");
        Some((target, rect, side))
    }

    fn board_pointer_released(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let zoom = self.board.zoom as f64;
        let (board, cards) = self.board_cards();
        match self.board.drag.take() {
            Some(Drag::Move { dx, dy, .. }) => self.move_selected(dx, dy, cx),
            Some(Drag::Resize { id, left, dx, .. }) => {
                if dx != 0.
                    && let Some(mut node) = cards.into_iter().find(|n| n.id == id)
                {
                    (node.x, node.w) = resized(&node, left, dx as f64 / zoom);
                    self.change_board(cx, |doc| doc.put_node(&node));
                }
            }
            Some(Drag::Connect { from, side, .. }) => {
                let target = self.connect_target(&from, self.surface_point(position));
                let duplicate = |to: &str| board.edges.iter().any(|e| e.from == from && e.to == to);
                if let (Some(source), Some((target, _, to_side))) = (cards.iter().find(|n| n.id == from), target)
                    && !duplicate(&target.id)
                {
                    let edge = BoardEdge {
                        id: self.doc.new_id(),
                        from: from.clone(),
                        to: target.id.clone(),
                        from_side: side.to_owned(),
                        to_side: to_side.to_owned(),
                        ..Default::default()
                    };
                    self.board.select(Some(Selected::Edge(edge.id.clone())));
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
            Some(Drag::MoveEnd { edge: id, to_end, .. }) => {
                let Some(mut edge) = board.edges.iter().find(|edge| edge.id == id).cloned() else { return };
                let fixed = if to_end { edge.from.clone() } else { edge.to.clone() };
                // Let go away from any card, the connector stays as it was.
                if let Some((target, _, side)) = self.connect_target(&fixed, self.surface_point(position)) {
                    if to_end {
                        (edge.to, edge.to_side) = (target.id.clone(), side.to_owned());
                    } else {
                        (edge.from, edge.from_side) = (target.id.clone(), side.to_owned());
                    }
                    let twin = board.edges.iter().any(|e| e.id != edge.id && e.from == edge.from && e.to == edge.to);
                    let unchanged = board.edges.iter().any(|e| *e == edge);
                    if !twin && !unchanged {
                        // The page's own note is only in the document once something refers to it.
                        self.change_board(cx, |doc| {
                            doc.put_node(&target)?;
                            doc.put_edge(&edge)
                        });
                    }
                }
            }
            Some(Drag::Pan { .. } | Drag::Area { .. } | Drag::Erase) | None => {}
        }
        cx.notify();
    }

    // ---- Copy and paste ----

    /// The selected cards and drawings, with the connectors between the
    /// cards. The page's own note becomes a note with its title and text.
    fn collect_selected(&self) -> Option<Copied> {
        let (board, cards) = self.board_cards();
        let heights = self.board.heights.borrow();
        let nodes: Vec<BoardNode> = cards
            .iter()
            .filter(|node| self.board.node_selected(&node.id))
            .map(|node| {
                if !self.is_body(node) {
                    return node.clone();
                }
                let body = self.doc.text();
                let text = format!("# {}\n\n{}", self.page.title.trim(), body.trim()).trim().to_owned();
                BoardNode { kind: NodeKind::Text, page_id: None, text, ..node.clone() }
            })
            .collect();
        let copied = |id: &str| nodes.iter().any(|node| node.id == id);
        let edges: Vec<BoardEdge> =
            board.edges.iter().filter(|edge| copied(&edge.from) && copied(&edge.to)).cloned().collect();
        let strokes: Vec<Stroke> =
            board.strokes.iter().filter(|stroke| self.board.stroke_selected(&stroke.id)).cloned().collect();
        if nodes.is_empty() && strokes.is_empty() {
            return None;
        }
        // As text: the notes' markdown and links to the pages, for pasting
        // into a page or into another program.
        let mut parts: Vec<String> = nodes
            .iter()
            .filter_map(|node| match (&node.kind, &node.page_id) {
                (NodeKind::Page, Some(page_id)) => {
                    let title = self.titles.get(page_id).cloned().unwrap_or_else(|| "Page".to_owned());
                    Some(format!("[{title}]({PAGE_SCHEME}{page_id})"))
                }
                _ => Some(node.text.trim().to_owned()).filter(|text| !text.is_empty()),
            })
            .collect();
        if parts.is_empty() {
            parts.push(if strokes.len() == 1 { "A drawing".to_owned() } else { format!("{} drawings", strokes.len()) });
        }
        let heights = nodes.iter().filter_map(|node| Some((node.id.clone(), *heights.get(&node.id)?))).collect();
        Some(Copied { text: parts.join("\n\n"), nodes, edges, strokes, heights })
    }

    /// Puts the selection on the clipboard. Returns whether there was one.
    fn copy_selected(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(copied) = self.collect_selected() else { return false };
        cx.write_to_clipboard(ClipboardItem::new_string(copied.text.clone()));
        COPIED.with(|slot| *slot.borrow_mut() = Some(copied));
        cx.notify();
        true
    }

    fn cut_selected(&mut self, cx: &mut Context<Self>) {
        if !self.read_only() && self.copy_selected(cx) {
            self.delete_selected(cx);
        }
    }

    fn duplicate_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(copied) = self.collect_selected() {
            self.paste_copied(copied, Placement::By((DUPLICATE_OFFSET, DUPLICATE_OFFSET)), cx);
        }
    }

    /// Where a paste goes: under the mouse if it is over the board, else in
    /// the middle of what is visible.
    pub(crate) fn paste_point(&self) -> (f64, f64) {
        match self.board.pointer.filter(|pointer| self.board.bounds.get().contains(pointer)) {
            Some(pointer) => self.board_point(pointer),
            None => self.visible_center(),
        }
    }

    /// Something was pasted on the board: what was copied from a board, or
    /// else text, which becomes a note, or a picture, which is uploaded
    /// into a note.
    pub(crate) fn board_paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() || self.board.editing.is_some() {
            return;
        }
        let at = self.paste_point();
        match crate::media::pasted(&item) {
            crate::media::Pasted::Text(text) => {
                let copied =
                    COPIED.with(|slot| slot.borrow().clone()).filter(|copied| copied.text.trim() == text.trim());
                match copied {
                    Some(copied) => self.paste_copied(copied, Placement::At(at), cx),
                    None if !text.trim().is_empty() => self.paste_note(text.trim().to_owned(), at, cx),
                    None => {}
                }
            }
            crate::media::Pasted::Image(image) => self.upload_image_onto_board(image, at, window, cx),
            crate::media::Pasted::Files(paths) => self.board_files(paths, at, window, cx),
            crate::media::Pasted::Nothing => {}
        }
    }

    /// Files pasted or dropped on the board (desktop paths): each becomes
    /// a note, the picture or a link to the file.
    #[cfg_attr(target_family = "wasm", allow(unused_variables))]
    fn board_files(&mut self, paths: Vec<std::path::PathBuf>, at: (f64, f64), window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(not(target_family = "wasm"))]
        {
            let files = paths.into_iter().filter_map(crate::net::file_at).collect();
            self.upload_onto_board(files, at, window, cx);
        }
    }

    /// Pastes what was last copied on any board, without the system
    /// clipboard, which a browser lets be read only after asking.
    fn paste_from_app(&mut self, cx: &mut Context<Self>) {
        if let Some(copied) = COPIED.with(|slot| slot.borrow().clone()) {
            self.paste_copied(copied, Placement::At(self.visible_center()), cx);
        }
    }

    /// A new note holding `text`, centred across `at`.
    pub(crate) fn paste_note(&mut self, text: String, at: (f64, f64), cx: &mut Context<Self>) {
        let node = BoardNode {
            id: self.doc.new_id(),
            kind: NodeKind::Text,
            page_id: None,
            text,
            x: at.0 - NOTE_W / 2.,
            y: at.1 - 40.,
            w: NOTE_W,
            h: 0.,
            color: None,
            scale: 1.0,
        };
        self.board.tool = Tool::Select;
        self.board.select(Some(Selected::Node(node.id.clone())));
        self.change_board(cx, |doc| doc.put_node(&node));
    }

    /// Adds copies of `copied` to this board, as one step to undo, and
    /// selects them. A card for a page that already has one here, or for
    /// this page, is not repeated: connectors join the card already here.
    fn paste_copied(&mut self, copied: Copied, placement: Placement, cx: &mut Context<Self>) {
        if self.read_only() {
            return;
        }
        let (board, cards) = self.board_cards();
        let body = cards[0].clone();

        // The extent of what was copied, to place it as a whole.
        let (mut left, mut top, mut right, mut bottom) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for node in &copied.nodes {
            let h = match node.kind {
                NodeKind::Page => fixed_h(node),
                _ => copied.heights.get(&node.id).copied().unwrap_or(UNMEASURED_H) as f64,
            };
            (left, top) = (left.min(node.x), top.min(node.y));
            (right, bottom) = (right.max(node.x + node.w.max(min_w(node))), bottom.max(node.y + h));
        }
        for &(x, y) in copied.strokes.iter().flat_map(|stroke| &stroke.points) {
            (left, top, right, bottom) = (left.min(x), top.min(y), right.max(x), bottom.max(y));
        }
        if left > right {
            return;
        }
        let (dx, dy) = match placement {
            Placement::At((x, y)) => (x - (left + right) / 2., y - (top + bottom) / 2.),
            Placement::By(offset) => offset,
        };

        let mut ids: HashMap<Id, Id> = HashMap::new();
        let mut nodes = Vec::new();
        for node in &copied.nodes {
            let here = match (&node.kind, &node.page_id) {
                (NodeKind::Page, Some(page)) if *page == self.page.id => Some(body.id.clone()),
                (NodeKind::Page, Some(page)) => {
                    cards.iter().find(|card| card.page_id.as_ref() == Some(page)).map(|card| card.id.clone())
                }
                _ => None,
            };
            if let Some(here) = here {
                ids.insert(node.id.clone(), here);
                continue;
            }
            let id = self.doc.new_id();
            if let Some(height) = copied.heights.get(&node.id) {
                self.board.heights.borrow_mut().insert(id.clone(), *height);
            }
            ids.insert(node.id.clone(), id.clone());
            nodes.push(BoardNode { id, x: node.x + dx, y: node.y + dy, ..node.clone() });
        }
        let mut edges: Vec<BoardEdge> = Vec::new();
        for edge in &copied.edges {
            let (Some(from), Some(to)) = (ids.get(&edge.from), ids.get(&edge.to)) else { continue };
            let exists = |e: &BoardEdge| e.from == *from && e.to == *to;
            if from == to || board.edges.iter().any(exists) || edges.iter().any(exists) {
                continue;
            }
            edges.push(BoardEdge { id: self.doc.new_id(), from: from.clone(), to: to.clone(), ..edge.clone() });
        }
        let strokes: Vec<Stroke> = copied
            .strokes
            .iter()
            .map(|stroke| Stroke {
                id: self.doc.new_id(),
                points: stroke.points.iter().map(|(x, y)| (x + dx, y + dy)).collect(),
                ..stroke.clone()
            })
            .collect();
        // The page's own note is only in the document once something refers to it.
        let body_joined = edges.iter().any(|edge| edge.from == body.id || edge.to == body.id);

        self.board.tool = Tool::Select;
        self.board.selected = nodes.iter().map(|node| Selected::Node(node.id.clone())).collect();
        self.board.selected.extend(edges.iter().map(|edge| Selected::Edge(edge.id.clone())));
        self.board.selected.extend(strokes.iter().map(|stroke| Selected::Stroke(stroke.id.clone())));
        self.change_board(cx, |doc| {
            if body_joined {
                doc.put_node(&body)?;
            }
            nodes.iter().try_for_each(|node| doc.put_node(node))?;
            edges.iter().try_for_each(|edge| doc.put_edge(edge))?;
            strokes.iter().try_for_each(|stroke| doc.put_stroke(stroke))
        });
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
    /// or erases. Otherwise a drag that starts on a drawing or a card moves
    /// it, with the rest of the selection, or pulls a connector out of the
    /// side of the selected card it starts at; any other moves the surface.
    /// Returns whether the drag is taken.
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
                let selecting = self.board.tool == Tool::Select && !self.read_only() && self.board.editing.is_none();
                // The ends of the selected connector, then drawings, lie over the cards.
                if selecting && let Some((edge, to_end)) = self.selected_edge_end(start, END_REACH_TOUCH) {
                    self.board.drag = Some(Drag::MoveEnd { edge, to_end, at: event.position });
                    return true;
                }
                if selecting && let Some(id) = self.stroke_at(start, EDGE_REACH_TOUCH / 2.) {
                    self.press_item(Selected::Stroke(id), start, false, cx);
                    return true;
                }
                // A connector's label is above the cards: a tap on it selects
                // the connector when the touch ends, as on the empty surface.
                let on_label = self.board.tool == Tool::Select
                    && !self.read_only()
                    && self.edge_at(start, EDGE_REACH_TOUCH / 2., false).is_some();
                if (hit.is_none() || on_label || self.board.tool == Tool::Hand) && !drawing && self.board.tool != Tool::Note {
                    // The surface pans in every direction at once; the
                    // platform's own panning keeps to one axis.
                    self.board.drag = Some(Drag::Pan { start, pan: self.board.pan, middle: false });
                    return true;
                }
                if self.read_only() {
                    return false;
                }
                if drawing {
                    self.surface_pressed(start, false, window, cx);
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
                let item = Selected::Node(node.id.clone());
                // The dots are small; a finger gets the whole edge of the card.
                let side = (self.board.only() == Some(&item)).then(|| rect.side_touched(at, TOUCH_DOT_REACH)).flatten();
                if let Some(side) = side {
                    self.board.drag = Some(Drag::Connect { from: node.id.clone(), side, at: event.position });
                } else {
                    self.press_item(item, start, false, cx);
                }
            }
            TouchPhase::Moved => {
                if self.board.drag.is_none() {
                    return false;
                }
                self.drag_to(event.position, true, cx);
            }
            TouchPhase::Ended => {
                let Some(drag) = &self.board.drag else { return false };
                // A tap on a connector selects it; on the empty surface it
                // lets go of the selection.
                if let Drag::Pan { start, .. } = drag
                    && (f(event.position.x - start.x).abs() + f(event.position.y - start.y).abs()) < 8.
                {
                    let start = *start;
                    let edge = if self.board.tool == Tool::Select && !self.read_only() {
                        self.edge_at(start, EDGE_REACH_TOUCH, true).map(Selected::Edge)
                    } else {
                        None
                    };
                    self.board.select(edge);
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
        let modifiers = &event.keystroke.modifiers;
        let command = (modifiers.control || modifiers.platform) && !modifiers.alt && !modifiers.shift;
        if command && key == "c" {
            if self.copy_selected(cx) {
                cx.stop_propagation();
            }
            return;
        }
        if self.read_only() {
            return;
        }
        if command && key == "v" {
            // In a browser the key is left to it: it hands over what is on
            // the clipboard in a paste event, which reaches `board_paste`.
            if !cfg!(target_family = "wasm")
                && let Some(item) = cx.read_from_clipboard()
            {
                self.board_paste(item, window, cx);
                cx.stop_propagation();
            }
            return;
        }
        if key == "space" && !modifiers.modified() {
            if !self.board.space {
                self.board.space = true;
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        if (modifiers.control || modifiers.platform) && !modifiers.alt {
            match (key, modifiers.shift) {
                ("z", false) => self.undo(false, window, cx),
                ("z", true) | ("y", false) => self.undo(true, window, cx),
                ("a", false) => self.select_all(cx),
                ("x", false) => self.cut_selected(cx),
                ("d", false) => self.duplicate_selected(cx),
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
                self.board.selected.clear();
                self.set_tool(Tool::Select, cx);
            }
            "v" => self.set_tool(Tool::Select, cx),
            "h" => self.set_tool(Tool::Hand, cx),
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
    fn render_tools(&self, board: &Board, cards: &[BoardNode], compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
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
            .child(tool_button("tool-select", Lucide::MousePointer2, "Select and move (V); Shift adds", Tool::Select, cx))
            // A finger moves the board anyway; small screens keep the room.
            .when(!compact, |this| {
                this.child(tool_button("tool-hand", Lucide::Hand, "Move the board (H, or hold Space)", Tool::Hand, cx))
            })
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
            self.render_selection_actions(board, cards, cx).or_else(|| {
                // Without a keyboard, what was copied is pasted from here.
                let copied = COPIED.with(|slot| slot.borrow().is_some());
                (compact && copied && !self.read_only() && tool == Tool::Select).then(|| {
                    self.bar(cx).child(
                        Button::new("board-paste")
                            .ghost()
                            .small()
                            .icon(Lucide::ClipboardPaste)
                            .label("Paste")
                            .on_click(cx.listener(|this, _, _, cx| this.paste_from_app(cx))),
                    )
                })
            })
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

    /// A row of colour swatches; `chosen` is the colour in use, if one is.
    fn swatches(
        &self,
        id: &'static str,
        chosen: Option<&str>,
        pick: impl Fn(&mut Self, &str, &mut Context<Self>) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> Vec<Stateful<Div>> {
        PEN_COLORS
            .iter()
            .enumerate()
            .map(|(ix, color)| {
                let pick = pick.clone();
                div()
                    .id((id, ix))
                    .size_5()
                    .mx_0p5()
                    .rounded_full()
                    .border_2()
                    .border_color(if chosen == Some(*color) { cx.theme().primary } else { cx.theme().border })
                    .bg(ink(color, cx))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| pick(this, color, cx)))
            })
            .collect()
    }

    /// The sides a connector is attached to, to choose from.
    fn render_sides(&self, edge: &BoardEdge, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let choices = |end: &'static str, current: &str, cx: &mut Context<Self>| {
            let options: [(&'static str, Option<Lucide>, &'static str); 5] = [
                ("", None, "Facing the other card"),
                ("top", Some(Lucide::ArrowUp), "Top"),
                ("right", Some(Lucide::ArrowRight), "Right"),
                ("bottom", Some(Lucide::ArrowDown), "Bottom"),
                ("left", Some(Lucide::ArrowLeft), "Left"),
            ];
            let mut row = h_flex()
                .gap_0p5()
                .child(div().px_1().text_xs().text_color(muted).child(if end == "from" { "From" } else { "To" }));
            for (ix, (side, icon, tip)) in options.into_iter().enumerate() {
                let mut changed = edge.clone();
                if end == "from" {
                    changed.from_side = side.to_owned();
                } else {
                    changed.to_side = side.to_owned();
                }
                let button = Button::new((if end == "from" { "edge-from-side" } else { "edge-to-side" }, ix))
                    .ghost()
                    .xsmall()
                    .selected(current == side)
                    .tooltip(tip)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let edge = changed.clone();
                        this.change_board(cx, |doc| doc.put_edge(&edge));
                    }));
                row = row.child(match icon {
                    Some(icon) => button.icon(icon),
                    None => button.label("Auto"),
                });
            }
            row
        };
        let from = choices("from", &edge.from_side, cx);
        let to = choices("to", &edge.to_side, cx);
        self.bar(cx).flex_wrap().justify_center().child(from).child(div().w(px(1.)).h_4().mx_1().bg(cx.theme().border)).child(to)
    }

    /// What can be done with what is selected.
    fn render_selection_actions(&self, board: &Board, cards: &[BoardNode], cx: &mut Context<Self>) -> Option<Div> {
        let read_only = self.read_only();
        let only = self.board.only();
        let node = match only {
            Some(Selected::Node(id)) => cards.iter().find(|n| &n.id == id).cloned(),
            _ => None,
        };
        let edge = match only {
            Some(Selected::Edge(id)) if !read_only => board.edges.iter().find(|e| &e.id == id).cloned(),
            _ => None,
        };
        let strokes: Vec<Stroke> = if read_only {
            Vec::new()
        } else {
            board.strokes.iter().filter(|stroke| self.board.stroke_selected(&stroke.id)).cloned().collect()
        };
        let is_body = node.as_ref().is_some_and(|node| self.is_body(node));
        // A card of another page that still exists can be followed to it.
        let open = node
            .as_ref()
            .filter(|_| !is_body)
            .and_then(|node| node.page_id.clone())
            .filter(|page_id| self.titles.contains_key(page_id));
        let write = node.clone().filter(|node| !read_only && self.grows(node) && self.board.editing.is_none());
        let count = self.board.selected.len();
        let can_delete = !read_only && count > 0 && !(is_body && count == 1);
        // Anything selected can at least be copied.
        if count == 0 {
            return None;
        }
        // The drawings selected can be given another colour, all at once.
        let stroke_colors = (!strokes.is_empty()).then(|| {
            let first = strokes[0].color.clone();
            let same = strokes.iter().all(|stroke| stroke.color == first);
            let recolor = move |this: &mut Self, color: &str, cx: &mut Context<Self>| {
                let changed: Vec<Stroke> =
                    strokes.iter().cloned().map(|stroke| Stroke { color: color.to_owned(), ..stroke }).collect();
                this.change_board(cx, |doc| changed.iter().try_for_each(|stroke| doc.put_stroke(stroke)));
            };
            self.swatches("stroke-color", same.then_some(first.as_str()), recolor, cx)
        });
        let sides = edge.as_ref().map(|edge| self.render_sides(edge, cx));
        let scale_menu = (!read_only).then(|| self.render_scale_menu(cards, cx)).flatten();
        let actions = self
            .bar(cx)
            .when(count > 1, |this| {
                this.child(div().px_2().text_sm().text_color(cx.theme().muted_foreground).child(format!("{count} selected")))
            })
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
            .children(scale_menu)
            .when_some(stroke_colors, |this, swatches| this.children(swatches))
            .when_some(edge, |this, edge| {
                let recolor = {
                    let edge = edge.clone();
                    move |this: &mut Self, color: &str, cx: &mut Context<Self>| {
                        let edge = BoardEdge { color: color.to_owned(), ..edge.clone() };
                        this.change_board(cx, |doc| doc.put_edge(&edge));
                    }
                };
                let swatches = self
                    .swatches("edge-color", Some(edge.color.as_str()), recolor, cx)
                    .into_iter()
                    .enumerate()
                    // The usual connector colour is the muted one, not the text colour.
                    .map(|(ix, swatch)| if ix == 0 { swatch.bg(cx.theme().muted_foreground) } else { swatch });
                this.children(swatches).child(div().w(px(1.)).h_4().mx_1().bg(cx.theme().border)).child(
                    Button::new("board-label").ghost().small().label("Label…").on_click(cx.listener(
                        move |this, _, window, cx| this.prompt_label(edge.clone(), window, cx),
                    )),
                )
            })
            .when_some(node.as_ref().filter(|_| self.can_comment(cx)), |this, node| {
                let anchor = if is_body { Anchor::Page } else { Anchor::Card { node: node.id.clone() } };
                this.child(
                    Button::new("board-comment")
                        .ghost()
                        .small()
                        .icon(Lucide::MessageSquarePlus)
                        .tooltip("Comment")
                        .on_click(cx.listener(move |this, _, window, cx| this.comment_on(anchor.clone(), window, cx))),
                )
            })
            .when(count > 0 && self.board.editing.is_none(), |this| {
                this.child(
                    Button::new("board-copy")
                        .ghost()
                        .small()
                        .icon(Lucide::Copy)
                        .tooltip("Copy (Ctrl+C)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.copy_selected(cx);
                        })),
                )
                .when(!read_only, |this| {
                    this.child(
                        Button::new("board-duplicate")
                            .ghost()
                            .small()
                            .icon(Lucide::CopyPlus)
                            .tooltip("Duplicate (Ctrl+D)")
                            .on_click(cx.listener(|this, _, _, cx| this.duplicate_selected(cx))),
                    )
                })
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
            });
        Some(v_flex().items_center().gap_2().children(sides).child(actions))
    }

    /// The scale of the selected cards, to choose another: "Scale 100%", or
    /// "Scale mixed" when they differ. None when no card is selected.
    fn render_scale_menu(&self, cards: &[BoardNode], cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let scales: Vec<f64> =
            cards.iter().filter(|node| self.board.node_selected(&node.id)).map(|node| node.scale).collect();
        let first = *scales.first()?;
        let same = scales.iter().all(|scale| (scale - first).abs() < 1e-6).then_some(first);
        let view = cx.entity();
        let button = Button::new("board-scale")
            .ghost()
            .small()
            .label(format!("Scale {}", same.map(percent).unwrap_or_else(|| "mixed".into())))
            .tooltip("How large the card is drawn")
            .dropdown_menu(move |mut menu, window, _| {
                for scale in SCALES {
                    let chosen = same.is_some_and(|same| (same - scale).abs() < 1e-6);
                    menu = menu.item(
                        PopupMenuItem::new(percent(scale))
                            .checked(chosen)
                            .on_click(window.listener_for(&view, move |this, _, _, cx| this.scale_selected(scale, cx))),
                    );
                }
                menu
            });
        Some(button)
    }

    /// Gives every selected card `scale`, as one step to undo. Each keeps
    /// its top left corner, and its width grows with it, so its text wraps
    /// where it did.
    fn scale_selected(&mut self, scale: f64, cx: &mut Context<Self>) {
        let (_, cards) = self.board_cards();
        let changed: Vec<BoardNode> = cards
            .into_iter()
            .filter(|node| self.board.node_selected(&node.id) && (node.scale - scale).abs() > 1e-6)
            .map(|node| BoardNode { w: node.w.max(min_w(&node)) * scale / node.scale, scale, ..node })
            .collect();
        if !changed.is_empty() {
            self.change_board(cx, |doc| changed.iter().try_for_each(|node| doc.put_node(node)));
        }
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
        let selected = self.board.node_selected(&node.id);
        // Its width can be changed, and connectors pulled out of it, when it is all that is selected.
        let alone = self.board.only() == Some(&Selected::Node(node.id.clone()));
        let editing = self.board.editing.as_deref() == Some(node.id.as_str());
        let (is_body, grows) = (self.is_body(node), self.grows(node));
        let muted = cx.theme().muted_foreground;

        // Everything inside is sized in rems, which `Scaled` ties to the zoom.
        let content = if is_body {
            let text = self.doc.text();
            v_flex()
                .p(rems(CARD_PAD))
                .gap(rems(0.5))
                // The page's title, drawn as a top heading in a note is.
                .child(
                    div()
                        .text_size(rems(1.7))
                        .line_height(rems(2.25))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(self.page.title.clone()),
                )
                .child(if editing {
                    self.render_note_editor(cx)
                } else if text.trim().is_empty() {
                    div()
                        .text_color(muted)
                        .child(if read_only { "" } else { "Double-click to write." })
                        .into_any_element()
                } else {
                    rich::render_static(&text, &rich::Around { page: Some(self.page.id.clone()), ..Default::default() }, cx)
                })
        } else if node.kind == NodeKind::Text {
            v_flex().p(rems(CARD_PAD)).child(if editing {
                self.render_note_editor(cx)
            } else if node.text.trim().is_empty() {
                div().text_color(muted).child("Empty note").into_any_element()
            } else {
                rich::render_static(&node.text, &rich::Around::default(), cx)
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
        // Per card, so that hovering one card reveals only its own connector dots.
        let hover_group = SharedString::from(format!("board-node-{}", node.id));
        let handles = !read_only && matches!(self.board.tool, Tool::Select | Tool::Note) && !editing && !self.board.space;
        // While a connector is pulled over this card, its dots show where it
        // can hold on, the one it would take larger.
        let pulling = match &self.board.drag {
            Some(Drag::Connect { from, at, .. }) => Some((from.clone(), *at)),
            // The end being moved may go to any card but the one at the other end.
            Some(Drag::MoveEnd { edge, to_end, at }) => self
                .doc
                .board()
                .edges
                .into_iter()
                .find(|e| e.id == *edge)
                .map(|e| (if *to_end { e.from } else { e.to }, *at)),
            _ => None,
        };
        let target_side = match &pulling {
            Some((from, at)) if *from != node.id => {
                let pointer = self.surface_point(*at);
                match self.connect_target(from, pointer) {
                    Some((target, ..)) if target.id == node.id => Some(rect.side_near(pointer, SIDE_REACH)),
                    _ => None,
                }
            }
            _ => None,
        };
        let dots = SIDES.iter().map(|side| {
            let ((x, y), _) = rect.side(side).unwrap_or_default();
            let target = target_side.is_some();
            let size = if target_side == Some(Some(*side)) { 20. } else { 14. };
            let from = node.id.clone();
            let side: &'static str = side;
            div()
                .id(SharedString::from(format!("dot-{}-{side}", node.id)))
                .absolute()
                .left(px(x - rect.x - size / 2.))
                .top(px(y - rect.y - size / 2.))
                .size(px(size))
                .rounded_full()
                .border_2()
                .border_color(cx.theme().background)
                .bg(cx.theme().primary)
                .cursor_crosshair()
                .when(!target, |this| {
                    this.invisible()
                        .group_hover(hover_group.clone(), |style| style.visible())
                        .when(alone, |this| this.visible())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.board.drag = Some(Drag::Connect { from: from.clone(), side, at: event.position });
                                cx.notify();
                            }),
                        )
                })
        });
        let dots: Vec<_> = if handles || target_side.is_some() { dots.collect() } else { Vec::new() };

        div()
            .id(SharedString::from(format!("node-{}", node.id)))
            .group(hover_group.clone())
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px(rect.w))
            .when(!grows, |this| this.h(px(rect.h)))
            .rounded(px(10. * zoom * node.scale as f32))
            .border_1()
            .border_color(if selected { cx.theme().primary } else { cx.theme().border })
            .when(selected && !alone, |this| this.border_2())
            .bg(theme::card(cx))
            .shadow_sm()
            .when(!editing, |this| this.cursor_pointer())
            .child(Scaled::new(zoom * node.scale as f32, content.size_full().text_size(rems(0.95)).line_height(rems(1.5))))
            .children(measure)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if matches!(this.board.tool, Tool::Pen | Tool::Eraser) || this.board.panning() {
                        return; // the surface below draws, erases or moves
                    }
                    cx.stop_propagation();
                    this.board.tool = Tool::Select;
                    let node = &node_for_down;
                    if this.board.editing.as_deref() == Some(node.id.as_str()) {
                        return; // the press is in the text being written
                    }
                    this.stop_note_edit(cx);
                    window.focus(&this.board.focus, cx);
                    let add = event.modifiers.shift || event.modifiers.platform;
                    // Drawings lie over the cards: one under the pointer is what is pressed.
                    if !this.read_only()
                        && let Some(id) = this.stroke_at(event.position, EDGE_REACH_MOUSE)
                    {
                        this.press_item(Selected::Stroke(id), event.position, add, cx);
                        return;
                    }
                    if event.click_count >= 2 && !add {
                        this.board.select(Some(Selected::Node(node.id.clone())));
                        if this.grows(node) {
                            this.start_note_edit(node, window, cx);
                        } else if let Some(page_id) = node.page_id.clone().filter(|id| this.titles.contains_key(id)) {
                            cx.emit(PageEvent::Open(page_id));
                        }
                    } else {
                        this.press_item(Selected::Node(node.id.clone()), event.position, add, cx);
                    }
                    cx.notify();
                }),
            )
            // The left and right edges of a selected note change its width;
            // its height follows its text.
            .when(handles && alone && grows, |this| {
                this.children([true, false].map(|left| {
                    let id = node.id.clone();
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .map(|this| if left { this.left(px(-4.)) } else { this.right(px(-4.)) })
                        .w(px(8.))
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.board.drag =
                                    Some(Drag::Resize { id: id.clone(), left, start: event.position, dx: 0. });
                                cx.notify();
                            }),
                        )
                }))
            })
            // The dots connectors are pulled out of, one on each side.
            .children(dots)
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

        let body = cards.first().map(|card| card.id.clone()).unwrap_or_default();
        let others = self.peer_selections(&body, cx);
        let taken_by = |id: &str| others.iter().find(|(item, _)| item == id).map(|(_, color)| *color);

        let mut curves = Vec::new();
        let mut chips = Vec::new();
        for edge in &board.edges {
            let selected = self.board.is_selected(&Selected::Edge(edge.id.clone()));
            // A connector of its own colour keeps it when selected; its label shows the selection.
            let color = match edge.color.as_str() {
                "" if selected => cx.theme().primary,
                "" => cx.theme().muted_foreground,
                own => ink(own, cx),
            };
            let Some(curve) = self.edge_curve(edge, &rect_of, color) else { continue };
            curves.push(curve);

            // A connector's label sits on its middle. Without one there is a
            // dot, which is what selects the connector to label or delete it.
            let middle = curve.middle();
            let edge_for_down = edge.clone();
            // Centred on the middle, however many lines its words wrap onto.
            let chip = div().absolute().left(px(middle.0)).top(px(middle.1)).child(
                div()
                    .absolute()
                    .left(px(-LABEL_MAX_W / 2. * zoom))
                    .top_0()
                    .w(px(LABEL_MAX_W * zoom))
                    .h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("edge-{}", edge.id)))
                            .max_w(px(LABEL_MAX_W * zoom))
                            .px(px(6. * zoom))
                            .py(px(1. * zoom))
                            .rounded(px(6. * zoom))
                            .text_center()
                            .line_height(px(16. * zoom))
                            .border_1()
                            .border_color(if selected {
                                cx.theme().primary
                            } else {
                                taken_by(&edge.id).unwrap_or(cx.theme().border)
                            })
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
                            .child(if edge.label.is_empty() { "•".to_owned() } else { edge.label.clone() })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    if this.board.tool != Tool::Select || this.board.space {
                                        return;
                                    }
                                    cx.stop_propagation();
                                    if this.read_only() {
                                        return;
                                    }
                                    this.stop_note_edit(cx);
                                    window.focus(&this.board.focus, cx);
                                    let add = event.modifiers.shift || event.modifiers.platform;
                                    this.press_item(Selected::Edge(edge_for_down.id.clone()), event.position, add, cx);
                                    // A connector moves with its cards, not on its own.
                                    this.board.drag = None;
                                    if event.click_count >= 2 && !add {
                                        this.prompt_label(edge_for_down.clone(), window, cx);
                                    }
                                    cx.notify();
                                }),
                            ),
                    ),
            );
            chips.push(chip.into_any_element());

            // The selected connector's ends, which can be taken to another card.
            let alone = self.board.only() == Some(&Selected::Edge(edge.id.clone()));
            if alone && !read_only && self.board.tool == Tool::Select {
                for (to_end, at) in [(false, curve.from), (true, curve.to)] {
                    let edge_id = edge.id.clone();
                    chips.push(
                        div()
                            .id(SharedString::from(format!("edge-end-{}-{to_end}", edge.id)))
                            .absolute()
                            .left(px(at.0 - 6.))
                            .top(px(at.1 - 6.))
                            .size(px(12.))
                            .rounded_full()
                            .border_2()
                            .border_color(cx.theme().primary)
                            .bg(cx.theme().background)
                            .cursor_move()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.board.drag =
                                        Some(Drag::MoveEnd { edge: edge_id.clone(), to_end, at: event.position });
                                    cx.notify();
                                }),
                            )
                            .into_any_element(),
                    );
                }
            }
        }
        if let Some(Drag::Connect { from, side, at }) = &self.board.drag
            && let Some(rect) = rect_of(from)
        {
            let pointer = self.surface_point(*at);
            // Over a side of a card it would join, the end lies on that side already.
            let (end, into) = match self.connect_target(from, pointer) {
                Some((_, target, side)) => target.side(side).unwrap_or((pointer, (0., 0.))),
                None => (pointer, (0., 0.)),
            };
            let (start, out) = rect.side(side).unwrap_or_else(|| rect.anchor_towards(end));
            curves.push(Curve::new(start, out, end, into, cx.theme().primary));
        }

        let bounds_cell = self.board.bounds.clone();
        let view = cx.entity().downgrade();
        #[cfg(target_family = "wasm")]
        let (focus, paste_view) = (self.board.focus.clone(), view.clone());
        let connectors = canvas(
            move |bounds, window, _| {
                bounds_cell.set(bounds);
                window.insert_hitbox(bounds, HitboxBehavior::Normal)
            },
            move |bounds, hitbox, window, _cx| {
                #[cfg(target_family = "wasm")]
                window.handle_input(&focus, BoardPaste(paste_view.clone()), _cx);
                // A touch is offered here before it becomes a tap or a pan;
                // taking it makes it a card drag or a pen stroke.
                window.on_mouse_event(move |event: &TouchDragEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    if event.phase == TouchPhase::Started && !touch_reaches(&hitbox, event.start_position, window, cx) {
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
        let moving = self.board.moving();
        let halo = cx.theme().primary;
        // Each line with its width, colour, the colour of the glow that
        // shows it is selected, and how far it is being moved on screen.
        type Line = (Vec<(f64, f64)>, f32, Hsla, Option<Hsla>, (f32, f32));
        let mut lines: Vec<Line> = board
            .strokes
            .iter()
            .map(|s| {
                let selected = self.board.stroke_selected(&s.id);
                let glow = if selected { Some(halo) } else { taken_by(&s.id) };
                (s.points.clone(), s.width as f32, ink(&s.color, cx), glow, if selected { moving } else { (0., 0.) })
            })
            .collect();
        if let Some(Drag::Draw { points }) = &self.board.drag {
            let color = ink(PEN_COLORS[self.board.color.min(PEN_COLORS.len() - 1)], cx);
            lines.push((points.clone(), if self.board.thick { 6. } else { 2.5 }, color, None, (0., 0.)));
        }
        let drawings = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let origin = bounds.origin;
                for (points, width, color, glow, (dx, dy)) in &lines {
                    let on_screen: Vec<Point<Pixels>> = points
                        .iter()
                        .map(|(x, y)| {
                            point(
                                origin.x + px(*x as f32 * zoom + pan.0 + dx),
                                origin.y + px(*y as f32 * zoom + pan.1 + dy),
                            )
                        })
                        .collect();
                    let width = (width * zoom).max(1.);
                    if let Some(glow) = glow {
                        paint_line(&on_screen, px(width + 8.), glow.opacity(0.35), window);
                    }
                    paint_line(&on_screen, px(width), *color, window);
                }
            },
        )
        .absolute()
        .size_full();

        // The rectangle being drawn to select what it touches.
        let area = match &self.board.drag {
            Some(Drag::Area { start, at, .. }) => {
                let area = Rect::spanning(self.surface_point(*start), self.surface_point(*at));
                Some(
                    div()
                        .absolute()
                        .left(px(area.x))
                        .top(px(area.y))
                        .w(px(area.w))
                        .h(px(area.h))
                        .border_1()
                        .border_color(cx.theme().primary)
                        .bg(cx.theme().primary.opacity(0.08)),
                )
            }
            _ => None,
        };

        // The lines that what is being moved has snapped to.
        let guides: Vec<Div> = match &self.board.drag {
            Some(Drag::Move { guides, .. }) => guides
                .iter()
                .map(|guide| {
                    let on_screen = |at: f32, pan: f32| px(at * zoom + pan);
                    let length = px((guide.to - guide.from) * zoom);
                    let line = div().absolute().bg(ink(GUIDE_COLOR, cx));
                    if guide.upright {
                        line.left(on_screen(guide.at, pan.0) - px(0.5)).top(on_screen(guide.from, pan.1)).w(px(1.)).h(length)
                    } else {
                        line.left(on_screen(guide.from, pan.0)).top(on_screen(guide.at, pan.1) - px(0.5)).w(length).h(px(1.))
                    }
                })
                .collect(),
            _ => Vec::new(),
        };

        let nodes: Vec<AnyElement> = cards.iter().map(|n| self.render_node(n, cx).into_any_element()).collect();
        // Not inside the cards, whose borders are drawn over what is in them.
        let threads: Vec<AnyElement> = rects
            .iter()
            .filter_map(|(id, rect)| Some(self.render_card_threads(id, *rect, cx)?.into_any_element()))
            .collect();
        let people = self.render_peers(&rects, &body, cx);
        let tools = self.render_tools(&board, &cards, compact, cx).into_any_element();
        let zoom_bar = self.render_zoom(compact, cx).into_any_element();

        div()
            .id("board-surface")
            .track_focus(&self.board.focus)
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(theme::canvas(cx))
            .when(self.board.panning(), |this| {
                if matches!(self.board.drag, Some(Drag::Pan { .. })) { this.cursor_grabbing() } else { this.cursor_grab() }
            })
            .when(!self.board.panning() && !matches!(self.board.tool, Tool::Select) && !read_only, |this| {
                this.cursor_crosshair()
            })
            // Files dropped from the file manager: pictures land where dropped.
            .when(!read_only, |this| {
                this.drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target)).on_drop(cx.listener(
                    |this, paths: &ExternalPaths, window, cx| {
                        let at = this.paste_point();
                        this.board_files(paths.paths().to_vec(), at, window, cx);
                    },
                ))
            })
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| this.board_key(event, window, cx)))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, _, cx| {
                if event.keystroke.key == "space" && this.board.space {
                    this.board.space = false;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.board.focus, cx);
                    let add = event.modifiers.shift || event.modifiers.platform;
                    this.surface_pressed(event.position, add, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                this.board_pointer_moved(event, window, cx);
            }))
            .on_hover(cx.listener(|this, over: &bool, window, cx| {
                this.board.pointing = *over;
                this.tell_cursor(window, cx);
            }))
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
            .children(people)
            .children(threads)
            .children(area)
            .children(guides)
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


/// Whether a touch that starts at `at` is the surface's to take. Something
/// drawn over the surface (a dialog, a sheet, a menu, a floating toolbar)
/// occludes its hitbox and keeps its own taps: if the surface took the
/// touch as a drag, GPUI would never turn it into a click. Cards drawn on
/// the surface do not occlude it, so touches on them still reach it.
pub(crate) fn touch_reaches(hitbox: &Hitbox, at: Point<Pixels>, window: &mut Window, cx: &mut App) -> bool {
    hitbox.is_hovered_at(at, window) && !window.has_active_dialog(cx) && !window.has_active_sheet(cx)
}

#[cfg(test)]
mod tests {
    use super::{
        BoardNode, Curve, Guide, LABEL_MAX_W, NodeKind, Rect, Stroke, label_half_size, near_line,
        resized, snapped, stroke_rect,
    };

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
        let curve = Curve::between(from, "", to, "", Default::default());
        // The other card is mostly to the side: out of the right side, into the left.
        assert!(close(curve.from, (100., 25.)) && close(curve.to, (400., 125.)));
        assert!(close(curve.arrival(), (1., 0.)));
        let middle = curve.middle();
        assert!(middle.0 > 100. && middle.0 < 400. && middle.1 > 25. && middle.1 < 125.);
    }

    #[test]
    fn a_connector_keeps_to_the_sides_chosen() {
        let from = Rect { x: 0., y: 0., w: 100., h: 50. };
        let to = Rect { x: 400., y: 100., w: 100., h: 50. };
        // Out of the bottom and into the top, though the cards are side by side.
        let curve = Curve::between(from, "bottom", to, "top", Default::default());
        assert!(close(curve.from, (50., 50.)) && close(curve.to, (450., 100.)));
        assert!(close(curve.arrival(), (0., 1.)));
        // With only one side chosen, the other end faces that side's middle.
        let curve = Curve::between(from, "", to, "bottom", Default::default());
        assert!(close(curve.from, (100., 25.)) && close(curve.to, (450., 150.)));
    }

    #[test]
    fn a_pulled_connector_finds_the_side_it_is_dropped_on() {
        let card = Rect { x: 100., y: 100., w: 200., h: 80. };
        assert_eq!(card.side_near((298., 142.), 22.), Some("right"));
        assert_eq!(card.side_near((200., 105.), 22.), Some("top"));
        // In the middle of the card: no side, so it faces the other card.
        assert_eq!(card.side_near((200., 140.), 22.), None);
        // A finger near an edge, but not further in than a third of the card.
        assert_eq!(card.side_touched((290., 140.), 36.), Some("right"));
        assert_eq!(card.side_touched((200., 175.), 36.), Some("bottom"));
        assert_eq!(card.side_touched((200., 140.), 36.), None);
    }

    #[test]
    fn a_card_is_resized_by_either_edge() {
        let node = BoardNode {
            id: "n".to_owned(),
            kind: NodeKind::Text,
            page_id: None,
            text: String::new(),
            x: 100.,
            y: 0.,
            w: 300.,
            h: 0.,
            color: None,
            scale: 1.,
        };
        assert_eq!(resized(&node, false, 50.), (100., 350.));
        assert_eq!(resized(&node, true, -50.), (50., 350.));
        assert_eq!(resized(&node, true, 50.), (150., 250.));
        // At its narrowest, the edge that is not dragged is still in place.
        assert_eq!(resized(&node, true, 500.), (220., 180.));
        assert_eq!(resized(&node, false, -500.), (100., 180.));
    }

    #[test]
    fn a_moved_card_snaps_to_the_nearest_line() {
        let others = [Rect { x: 100., y: 0., w: 200., h: 50. }, Rect { x: 104., y: 300., w: 100., h: 50. }];
        // Its left edge is 1 from the first card's and 3 from the second's.
        let (by, guides) = snapped(Rect { x: 101., y: 120., w: 80., h: 40. }, &others, 6.);
        assert_eq!(by, (-1., 0.));
        assert_eq!(guides, [Guide { upright: true, at: 100., from: 0., to: 160. }]);
        // Middles line up too, and each direction snaps on its own.
        let (by, guides) = snapped(Rect { x: 162., y: 54., w: 80., h: 40. }, &others, 6.);
        assert_eq!(by, (-2., -4.));
        assert_eq!(
            guides,
            [
                Guide { upright: true, at: 200., from: 0., to: 90. },
                Guide { upright: false, at: 50., from: 100., to: 300. },
            ]
        );
        // The same size and in line: by its edges, without the middle.
        let (_, guides) = snapped(Rect { x: 102., y: 120., w: 200., h: 40. }, &others[..1], 6.);
        assert_eq!(guides.iter().map(|g| g.at).collect::<Vec<_>>(), [100., 300.]);
        // Out of reach of everything: it stays where it was put.
        assert_eq!(snapped(Rect { x: 500., y: 120., w: 80., h: 40. }, &others, 6.), ((0., 0.), Vec::new()));
    }

    #[test]
    fn a_guide_reaches_over_every_card_on_its_line() {
        let others = [Rect { x: 0., y: 0., w: 50., h: 50. }, Rect { x: 0., y: 400., w: 70., h: 50. }];
        let (by, guides) = snapped(Rect { x: 3., y: 200., w: 300., h: 60. }, &others, 6.);
        assert_eq!(by, (-3., 0.));
        assert_eq!(guides, [Guide { upright: true, at: 0., from: 0., to: 450. }]);
    }

    #[test]
    fn a_drawing_is_lined_up_by_its_outer_edge() {
        let mut stroke = Stroke {
            id: "s".to_owned(),
            points: vec![(10., 50.), (30., 20.), (50., 40.)],
            color: String::new(),
            width: 4.,
        };
        assert_eq!(stroke_rect(&stroke), Some(Rect { x: 8., y: 18., w: 44., h: 34. }));
        stroke.points.clear();
        assert_eq!(stroke_rect(&stroke), None);
    }

    #[test]
    fn a_long_label_wraps_instead_of_growing() {
        let (short_w, short_h) = label_half_size("blocks", 1.);
        let (long_w, long_h) = label_half_size(&"depends on ".repeat(12), 1.);
        assert!(short_w < 40. && short_h < 12.);
        // As wide as a label gets, and several lines tall.
        assert!((long_w - LABEL_MAX_W / 2.).abs() < 0.01 && long_h > 2. * short_h);
        let (zoomed_w, _) = label_half_size("blocks", 2.);
        assert!((zoomed_w - 2. * short_w).abs() < 0.01);
    }

    #[test]
    fn a_selection_area_spans_its_corners() {
        let area = Rect::spanning((300., 200.), (100., 50.));
        assert_eq!(area, Rect { x: 100., y: 50., w: 200., h: 150. });
        assert!(area.intersects(Rect { x: 280., y: 10., w: 100., h: 50. }));
        assert!(!area.intersects(Rect { x: 310., y: 10., w: 100., h: 50. }));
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
