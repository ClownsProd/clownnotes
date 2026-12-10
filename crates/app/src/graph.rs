//! The graph of an organization's pages, in the manner of Obsidian's graph
//! view: every page is a dot, every connection between two pages a line,
//! and a force simulation spreads them out so that connected pages gather.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use clown_core::*;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{Api, NetError};
use crate::{theme, ui};

// ---- The layout ----

/// What connects two pages.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    /// One is a sub-page of the other.
    Parent,
    /// A link in a note.
    Link,
    /// A card or a connector on a whiteboard.
    Board,
}

impl Kind {
    fn of(kind: &str) -> Option<Kind> {
        match kind {
            "parent" => Some(Kind::Parent),
            "wikilink" => Some(Kind::Link),
            "board_edge" | "board_card" => Some(Kind::Board),
            _ => None,
        }
    }
}

/// Two connected pages, whatever connects them, once.
#[derive(Clone, Debug)]
pub struct Link {
    pub a: usize,
    pub b: usize,
    pub kinds: Vec<Kind>,
}

/// How far apart connected pages settle.
const LINK_DISTANCE: f32 = 85.;
/// How hard pages push each other away.
const CHARGE: f32 = 320.;
/// Pages further apart than this do not push each other.
const CHARGE_REACH: f32 = 700.;
/// How hard everything is drawn towards the middle, which keeps pages
/// with no connections from drifting away.
const GRAVITY: f32 = 0.05;
/// The share of its speed a page keeps from one step to the next.
const KEEP_SPEED: f32 = 0.6;
const ALPHA_DECAY: f32 = 0.0228;
const ALPHA_MIN: f32 = 0.002;

/// A page's radius, which grows with how connected it is.
pub fn radius(degree: usize) -> f32 {
    4. + (degree as f32).sqrt() * 2.5
}

/// Pages and their connections, with where each page currently is.
pub struct Layout {
    pub ids: Vec<Id>,
    pub titles: Vec<String>,
    pub links: Vec<Link>,
    pub pos: Vec<(f32, f32)>,
    vel: Vec<(f32, f32)>,
    /// How lively the simulation still is; it calms down to nothing.
    pub alpha: f32,
    /// What `alpha` heads for: above nothing while a page is dragged.
    pub alpha_target: f32,
    /// A page held where the pointer is.
    pub pinned: Option<usize>,
}

impl Layout {
    /// Pages already placed keep their place, from `previous`.
    pub fn new(graph: &OrgGraph, previous: &HashMap<Id, (f32, f32)>) -> Self {
        let ids: Vec<Id> = graph.pages.iter().map(|p| p.id.clone()).collect();
        let titles = graph.pages.iter().map(|p| p.title.clone()).collect();
        let index: HashMap<&str, usize> = ids.iter().enumerate().map(|(ix, id)| (id.as_str(), ix)).collect();
        let mut pairs: HashMap<(usize, usize), Vec<Kind>> = HashMap::new();
        for edge in &graph.edges {
            let (Some(&a), Some(&b), Some(kind)) =
                (index.get(edge.from.as_str()), index.get(edge.to.as_str()), Kind::of(&edge.kind))
            else {
                continue;
            };
            if a == b {
                continue;
            }
            let kinds = pairs.entry((a.min(b), a.max(b))).or_default();
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        let mut links: Vec<Link> = pairs.into_iter().map(|((a, b), kinds)| Link { a, b, kinds }).collect();
        links.sort_by_key(|link| (link.a, link.b));
        // New pages start on a sunflower spiral, which spreads them evenly.
        let golden = std::f32::consts::PI * (3. - 5f32.sqrt());
        let pos = ids
            .iter()
            .enumerate()
            .map(|(ix, id)| {
                previous.get(id).copied().unwrap_or_else(|| {
                    let r = 12. * (ix as f32 + 0.5).sqrt();
                    let angle = ix as f32 * golden;
                    (r * angle.cos(), r * angle.sin())
                })
            })
            .collect();
        let count = ids.len();
        Self {
            ids,
            titles,
            links,
            pos,
            vel: vec![(0., 0.); count],
            alpha: 1.,
            alpha_target: 0.,
            pinned: None,
        }
    }

    pub fn settled(&self) -> bool {
        self.alpha < ALPHA_MIN && self.alpha_target == 0.
    }

    pub fn reheat(&mut self, alpha: f32) {
        self.alpha = self.alpha.max(alpha);
    }

    /// One step of the simulation, among the pages and links that are on.
    /// `degree` is each page's number of links that are on.
    pub fn tick(&mut self, nodes_on: &[bool], links_on: &[bool], degree: &[usize]) {
        let alpha = self.alpha;
        if alpha < ALPHA_MIN && self.alpha_target == 0. {
            return;
        }
        // Links pull their ends to the distance they like.
        for (link, _) in self.links.iter().zip(links_on).filter(|(_, on)| **on) {
            let (a, b) = (link.a, link.b);
            let (dx, dy) = (self.pos[b].0 - self.pos[a].0, self.pos[b].1 - self.pos[a].1);
            let length = (dx * dx + dy * dy).sqrt().max(0.01);
            let (da, db) = (degree[a].max(1) as f32, degree[b].max(1) as f32);
            let strength = 1. / da.min(db);
            let k = (length - LINK_DISTANCE) / length * alpha * strength;
            let (fx, fy) = (dx * k, dy * k);
            // The better connected end moves less.
            let bias = da / (da + db);
            self.vel[b].0 -= fx * bias;
            self.vel[b].1 -= fy * bias;
            self.vel[a].0 += fx * (1. - bias);
            self.vel[a].1 += fy * (1. - bias);
        }
        // Pages push each other apart, and do not overlap.
        let on: Vec<usize> = (0..self.pos.len()).filter(|&ix| nodes_on[ix]).collect();
        for (n, &i) in on.iter().enumerate() {
            for &j in &on[n + 1..] {
                let (mut dx, mut dy) = (self.pos[j].0 - self.pos[i].0, self.pos[j].1 - self.pos[i].1);
                if dx == 0. && dy == 0. {
                    // Exactly on top of each other: part them some way.
                    let angle = (i * 7 + j * 13) as f32;
                    (dx, dy) = (angle.cos() * 0.1, angle.sin() * 0.1);
                }
                let squared = dx * dx + dy * dy;
                if squared > CHARGE_REACH * CHARGE_REACH {
                    continue;
                }
                let push = CHARGE * alpha / squared.max(1.);
                self.vel[i].0 -= dx * push;
                self.vel[i].1 -= dy * push;
                self.vel[j].0 += dx * push;
                self.vel[j].1 += dy * push;
                let apart = radius(degree[i]) + radius(degree[j]) + 3.;
                let length = squared.sqrt();
                if length < apart {
                    let overlap = (apart - length) / length * 0.35;
                    self.vel[i].0 -= dx * overlap;
                    self.vel[i].1 -= dy * overlap;
                    self.vel[j].0 += dx * overlap;
                    self.vel[j].1 += dy * overlap;
                }
            }
        }
        for &ix in &on {
            if self.pinned == Some(ix) {
                self.vel[ix] = (0., 0.);
                continue;
            }
            let (x, y) = self.pos[ix];
            let (vx, vy) = self.vel[ix];
            let (vx, vy) = ((vx - x * GRAVITY * alpha) * KEEP_SPEED, (vy - y * GRAVITY * alpha) * KEEP_SPEED);
            self.vel[ix] = (vx, vy);
            self.pos[ix] = (x + vx, y + vy);
        }
        self.alpha += (self.alpha_target - self.alpha) * ALPHA_DECAY;
    }

    /// Puts a page somewhere and holds it still.
    pub fn place(&mut self, ix: usize, at: (f32, f32)) {
        self.pos[ix] = at;
        self.vel[ix] = (0., 0.);
    }
}

// ---- The view ----

pub enum GraphEvent {
    Open(Id),
    ShowNavigation,
    Failed(NetError),
}

enum Drag {
    Pan { start: Point<Pixels>, pan: (f32, f32), moved: bool },
    Node { ix: usize, start: Point<Pixels>, moved: bool },
}

const MIN_ZOOM: f32 = 0.08;
const MAX_ZOOM: f32 = 4.;
/// How far from a page, on screen, a click or a tap still finds it.
const REACH_MOUSE: f32 = 4.;
const REACH_TOUCH: f32 = 16.;

pub struct GraphView {
    api: Api,
    org_id: Id,
    layout: Option<Layout>,
    loading: bool,
    nodes_on: Vec<bool>,
    links_on: Vec<bool>,
    degree: Vec<usize>,
    show_parent: bool,
    show_links: bool,
    show_board: bool,
    show_unconnected: bool,
    /// Only the pages around this one, `depth` steps away at most.
    focus: Option<usize>,
    depth: usize,
    /// A page to show the surroundings of once the graph has arrived.
    wanted_focus: Option<Id>,
    zoom: f32,
    pan: (f32, f32),
    /// Whether the view was fitted to the pages since they last changed.
    fitted: bool,
    hover: Option<usize>,
    selected: Option<usize>,
    drag: Option<Drag>,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Where the bars over the surface are; touches on them are theirs.
    bars: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    search: Entity<InputState>,
    matches: HashSet<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<GraphEvent> for GraphView {}

impl GraphView {
    pub fn new(api: Api, org_id: Id, focus: Option<Id>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Find a page"));
        let _subscriptions = vec![cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.update_matches(cx);
                cx.notify();
            }
        })];
        let mut this = Self {
            api,
            org_id,
            layout: None,
            loading: true,
            nodes_on: Vec::new(),
            links_on: Vec::new(),
            degree: Vec::new(),
            show_parent: true,
            show_links: true,
            show_board: true,
            show_unconnected: true,
            focus: None,
            depth: 1,
            wanted_focus: focus,
            zoom: 1.,
            pan: (0., 0.),
            fitted: false,
            hover: None,
            selected: None,
            drag: None,
            bounds: Rc::new(Cell::new(Bounds::default())),
            bars: Rc::new(RefCell::new(Vec::new())),
            search,
            matches: HashSet::new(),
            _subscriptions,
        };
        this.reload(window, cx);
        this
    }

    pub fn org_id(&self) -> &str {
        &self.org_id
    }

    /// Shows the surroundings of a page, or the whole graph.
    pub fn set_focus(&mut self, page: Option<Id>, cx: &mut Context<Self>) {
        match (&self.layout, page) {
            (Some(layout), Some(id)) => {
                self.focus = layout.ids.iter().position(|p| *p == id);
                self.selected = self.focus;
            }
            (None, page) => self.wanted_focus = page,
            (_, None) => self.focus = None,
        }
        self.refresh(true);
        cx.notify();
    }

    /// Fetches the graph again; pages keep their places.
    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let path = format!("/api/orgs/{}/graph", self.org_id);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.get::<OrgGraph>(&path).await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match outcome {
                    Ok(graph) => this.take_graph(&graph, cx),
                    Err(error) => cx.emit(GraphEvent::Failed(error)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn take_graph(&mut self, graph: &OrgGraph, cx: &mut Context<Self>) {
        let ids = |ix: Option<usize>| ix.and_then(|ix| self.layout.as_ref().map(|l| l.ids[ix].clone()));
        let (focus, selected) = (ids(self.focus), ids(self.selected));
        let previous: HashMap<Id, (f32, f32)> = self
            .layout
            .as_ref()
            .map(|layout| layout.ids.iter().cloned().zip(layout.pos.iter().copied()).collect())
            .unwrap_or_default();
        let first = previous.is_empty();
        let mut layout = Layout::new(graph, &previous);
        let find = |id: Option<Id>| id.and_then(|id| layout.ids.iter().position(|p| *p == id));
        self.focus = find(self.wanted_focus.take().or(focus));
        self.selected = find(selected).or(self.focus);
        self.hover = None;
        self.drag = None;
        if !first {
            layout.alpha = 0.3;
        }
        self.layout = Some(layout);
        self.refresh(first);
        if first {
            // Most of the settling happens before anything is shown.
            if let Some(layout) = self.layout.as_mut() {
                for _ in 0..120 {
                    layout.tick(&self.nodes_on, &self.links_on, &self.degree);
                }
            }
        }
        self.update_matches(cx);
    }

    /// Works out what is shown after a change of filters or focus.
    fn refresh(&mut self, refit: bool) {
        let Some(layout) = self.layout.as_mut() else { return };
        let count = layout.ids.len();
        let kind_on = |kind: &Kind| match kind {
            Kind::Parent => self.show_parent,
            Kind::Link => self.show_links,
            Kind::Board => self.show_board,
        };
        self.links_on = layout.links.iter().map(|link| link.kinds.iter().any(kind_on)).collect();
        self.nodes_on = vec![true; count];
        if let Some(focus) = self.focus {
            // Only what is a few steps away.
            let mut steps = vec![usize::MAX; count];
            steps[focus] = 0;
            let mut queue = VecDeque::from([focus]);
            while let Some(ix) = queue.pop_front() {
                if steps[ix] >= self.depth {
                    continue;
                }
                for (link, _) in layout.links.iter().zip(&self.links_on).filter(|(_, on)| **on) {
                    let other = if link.a == ix {
                        link.b
                    } else if link.b == ix {
                        link.a
                    } else {
                        continue;
                    };
                    if steps[other] == usize::MAX {
                        steps[other] = steps[ix] + 1;
                        queue.push_back(other);
                    }
                }
            }
            self.nodes_on = steps.iter().map(|s| *s != usize::MAX).collect();
            for (on, link) in self.links_on.iter_mut().zip(&layout.links) {
                *on = *on && self.nodes_on[link.a] && self.nodes_on[link.b];
            }
        }
        self.degree = vec![0; count];
        for (link, _) in layout.links.iter().zip(&self.links_on).filter(|(_, on)| **on) {
            self.degree[link.a] += 1;
            self.degree[link.b] += 1;
        }
        if self.focus.is_none() && !self.show_unconnected {
            for ix in 0..count {
                self.nodes_on[ix] = self.degree[ix] > 0;
            }
        }
        if self.selected.is_some_and(|ix| !self.nodes_on[ix]) {
            self.selected = None;
        }
        layout.reheat(0.5);
        if refit {
            self.fitted = false;
        }
    }

    fn update_matches(&mut self, cx: &mut Context<Self>) {
        let text = self.search.read(cx).value().trim().to_lowercase();
        self.update_matches_with(&text);
    }

    fn update_matches_with(&mut self, text: &str) {
        self.matches = match (&self.layout, text.is_empty()) {
            (Some(layout), false) => layout
                .titles
                .iter()
                .enumerate()
                .filter(|(_, title)| title.to_lowercase().contains(text))
                .map(|(ix, _)| ix)
                .collect(),
            _ => HashSet::new(),
        };
    }

    // ---- Where things are ----

    fn surface_point(&self, position: Point<Pixels>) -> (f32, f32) {
        let origin = self.bounds.get().origin;
        (f32::from(position.x - origin.x), f32::from(position.y - origin.y))
    }

    fn to_world(&self, position: Point<Pixels>) -> (f32, f32) {
        let (x, y) = self.surface_point(position);
        ((x - self.pan.0) / self.zoom, (y - self.pan.1) / self.zoom)
    }

    /// The page shown at a point on screen.
    fn node_at(&self, position: Point<Pixels>, reach: f32) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        let (x, y) = self.surface_point(position);
        let mut best: Option<(usize, f32)> = None;
        for (ix, &(wx, wy)) in layout.pos.iter().enumerate() {
            if !self.nodes_on[ix] {
                continue;
            }
            let (sx, sy) = (wx * self.zoom + self.pan.0, wy * self.zoom + self.pan.1);
            let distance = ((sx - x).powi(2) + (sy - y).powi(2)).sqrt();
            let within = (radius(self.degree[ix]) * self.zoom).max(3.) + reach;
            if distance <= within && best.is_none_or(|(_, d)| distance < d) {
                best = Some((ix, distance));
            }
        }
        best.map(|(ix, _)| ix)
    }

    fn set_zoom(&mut self, zoom: f32, around: (f32, f32), cx: &mut Context<Self>) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let ratio = zoom / self.zoom;
        self.pan = (around.0 - (around.0 - self.pan.0) * ratio, around.1 - (around.1 - self.pan.1) * ratio);
        self.zoom = zoom;
        self.fitted = true;
        cx.notify();
    }

    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        let size = self.bounds.get().size;
        let middle = (f32::from(size.width) / 2., f32::from(size.height) / 2.);
        self.set_zoom(self.zoom * factor, middle, cx);
    }

    /// Zooms and pans so that every page shown fits.
    fn fit(&mut self) -> bool {
        let size = self.bounds.get().size;
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let Some(layout) = &self.layout else { return false };
        if width < 10. || height < 10. {
            return false;
        }
        let mut shown = layout.pos.iter().enumerate().filter(|(ix, _)| self.nodes_on[*ix]).map(|(_, p)| *p);
        let Some(first) = shown.next() else { return true };
        let (mut low, mut high) = (first, first);
        for (x, y) in shown {
            low = (low.0.min(x), low.1.min(y));
            high = (high.0.max(x), high.1.max(y));
        }
        let margin = 70.;
        let zoom = ((width - margin * 2.) / (high.0 - low.0).max(1.))
            .min((height - margin * 2.) / (high.1 - low.1).max(1.))
            .clamp(MIN_ZOOM, 1.6);
        let middle = ((low.0 + high.0) / 2., (low.1 + high.1) / 2.);
        self.zoom = zoom;
        self.pan = (width / 2. - middle.0 * zoom, height / 2. - middle.1 * zoom);
        true
    }

    // ---- Pointer and touch ----

    fn pressed(&mut self, position: Point<Pixels>, touch: bool, cx: &mut Context<Self>) {
        let reach = if touch { REACH_TOUCH } else { REACH_MOUSE };
        self.drag = Some(match self.node_at(position, reach) {
            Some(ix) => {
                if let Some(layout) = self.layout.as_mut() {
                    layout.pinned = Some(ix);
                }
                Drag::Node { ix, start: position, moved: false }
            }
            None => Drag::Pan { start: position, pan: self.pan, moved: false },
        });
        cx.notify();
    }

    fn dragged(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let world = self.to_world(position);
        let far = |start: Point<Pixels>| f32::from(position.x - start.x).abs() + f32::from(position.y - start.y).abs() > 5.;
        match &mut self.drag {
            Some(Drag::Pan { start, pan, moved }) => {
                *moved |= far(*start);
                if *moved {
                    self.pan = (pan.0 + f32::from(position.x - start.x), pan.1 + f32::from(position.y - start.y));
                    self.fitted = true;
                }
            }
            Some(Drag::Node { ix, start, moved }) => {
                *moved |= far(*start);
                if *moved && let Some(layout) = self.layout.as_mut() {
                    layout.place(*ix, world);
                    layout.alpha_target = 0.3;
                    layout.reheat(0.3);
                }
            }
            None => return,
        }
        cx.notify();
    }

    fn released(&mut self, touch: bool, cx: &mut Context<Self>) {
        if let Some(layout) = self.layout.as_mut() {
            layout.pinned = None;
            layout.alpha_target = 0.;
        }
        match self.drag.take() {
            Some(Drag::Node { ix, moved: false, .. }) => self.tapped(ix, touch, cx),
            Some(Drag::Pan { moved: false, .. }) => self.selected = None,
            _ => {}
        }
        cx.notify();
    }

    /// With a mouse a click opens the page. A finger has no hover, so the
    /// first tap shows the page's connections and the second opens it.
    fn tapped(&mut self, ix: usize, touch: bool, cx: &mut Context<Self>) {
        if touch && self.selected != Some(ix) {
            self.selected = Some(ix);
        } else if let Some(layout) = &self.layout {
            cx.emit(GraphEvent::Open(layout.ids[ix].clone()));
        }
    }

    fn touch_drag(&mut self, event: &TouchDragEvent, cx: &mut Context<Self>) -> bool {
        match event.phase {
            TouchPhase::Started => {
                let start = event.start_position;
                let on_bar = self.bars.borrow().iter().any(|bar| bar.contains(&start));
                if on_bar || !self.bounds.get().contains(&start) {
                    return false;
                }
                self.pressed(start, true, cx);
            }
            TouchPhase::Moved => {
                if self.drag.is_none() {
                    return false;
                }
                self.dragged(event.position, cx);
            }
            TouchPhase::Ended => {
                if self.drag.is_none() {
                    return false;
                }
                self.released(true, cx);
            }
            TouchPhase::Cancelled => {
                self.drag = None;
                if let Some(layout) = self.layout.as_mut() {
                    layout.pinned = None;
                    layout.alpha_target = 0.;
                }
            }
        }
        true
    }

    // ---- Rendering ----

    /// A bar over the surface; touches on it are not the surface's.
    fn bar(&self, cx: &mut Context<Self>) -> Div {
        let bars = self.bars.clone();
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
            .child(canvas(move |bounds, _, _| bars.borrow_mut().push(bounds), |_, _, _, _| {}).absolute().size_full())
    }

    fn filter_chip(
        &self,
        id: &'static str,
        label: &'static str,
        color: Option<Hsla>,
        on: bool,
        toggle: fn(&mut Self),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .id(id)
            .gap_1p5()
            .px_2()
            .py_0p5()
            .rounded_md()
            .border_1()
            .text_xs()
            .cursor_pointer()
            .border_color(if on { cx.theme().border } else { cx.theme().border.opacity(0.4) })
            .when(on, |this| this.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            .when(!on, |this| this.text_color(cx.theme().muted_foreground).line_through())
            .when_some(color, |this, color| {
                this.child(div().size(px(8.)).rounded_full().bg(if on { color } else { color.opacity(0.3) }))
            })
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                toggle(this);
                this.refresh(false);
                cx.notify();
            }))
    }

    fn kind_color(kind: Kind, cx: &App) -> Hsla {
        match kind {
            Kind::Parent => cx.theme().muted_foreground.opacity(0.45),
            Kind::Link => hsla(0.58, 0.55, 0.55, 0.85),
            Kind::Board => hsla(0.08, 0.75, 0.55, 0.85),
        }
    }

    fn render_chips(&self, cx: &mut Context<Self>) -> Div {
        h_flex()
            .gap_1()
            .flex_wrap()
            .child(self.filter_chip(
                "show-parent",
                "Sub-pages",
                Some(Self::kind_color(Kind::Parent, cx).opacity(1.)),
                self.show_parent,
                |this| this.show_parent = !this.show_parent,
                cx,
            ))
            .child(self.filter_chip(
                "show-links",
                "Links",
                Some(Self::kind_color(Kind::Link, cx)),
                self.show_links,
                |this| this.show_links = !this.show_links,
                cx,
            ))
            .child(self.filter_chip(
                "show-board",
                "Whiteboards",
                Some(Self::kind_color(Kind::Board, cx)),
                self.show_board,
                |this| this.show_board = !this.show_board,
                cx,
            ))
            .when(self.focus.is_none(), |this| {
                this.child(self.filter_chip(
                    "show-unconnected",
                    "Unconnected",
                    None,
                    self.show_unconnected,
                    |this| this.show_unconnected = !this.show_unconnected,
                    cx,
                ))
            })
    }

    fn render_header(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let search = div()
            .when(compact, |this| this.flex_1())
            .when(!compact, |this| this.w(px(200.)))
            .child(Input::new(&self.search).small().cleanable(true).prefix(Icon::new(IconName::Search).small()));
        let top = h_flex()
            .h(px(44.))
            .flex_shrink_0()
            .gap_3()
            .when(compact, |this| {
                this.child(
                    Button::new("show-navigation")
                        .ghost()
                        .small()
                        .icon(IconName::Menu)
                        .tooltip("Pages")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(GraphEvent::ShowNavigation))),
                )
            })
            .child(div().text_sm().font_medium().child("Graph"))
            .when(!compact, |this| this.child(self.render_chips(cx)).child(div().flex_1()))
            .child(search);
        v_flex()
            .when(compact, |this| this.px_2())
            .when(!compact, |this| this.px_4())
            .border_b_1()
            .border_color(cx.theme().border)
            .child(top)
            .when(compact, |this| this.child(div().pb_2().child(self.render_chips(cx))))
    }

    fn render_zoom(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let bar = self
            .bar(cx)
            .child(
                Button::new("graph-zoom-out")
                    .ghost()
                    .small()
                    .icon(IconName::Minus)
                    .tooltip("Zoom out")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1. / 1.25, cx))),
            )
            .child(
                div()
                    .w(px(44.))
                    .text_center()
                    .text_sm()
                    .child(format!("{}%", (self.zoom * 100.).round() as i32)),
            )
            .child(
                Button::new("graph-zoom-in")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .tooltip("Zoom in")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1.25, cx))),
            )
            .child(
                Button::new("graph-fit")
                    .ghost()
                    .small()
                    .icon(Lucide::LocateFixed)
                    .tooltip("Show every page")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.fitted = false;
                        cx.notify();
                    })),
            );
        div().absolute().when(compact, |this| this.top_3().right_3()).when(!compact, |this| this.bottom_4().left_4()).child(bar)
    }

    /// Over the surface: which page the graph is around, and the page
    /// chosen with a tap.
    fn render_overlays(&self, compact: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(layout) = &self.layout else { return Vec::new() };
        let mut overlays = Vec::new();
        if let Some(focus) = self.focus {
            let title = layout.titles[focus].clone();
            let depth = self.depth;
            overlays.push(
                div()
                    .absolute()
                    .top_3()
                    .left_3()
                    .when(compact, |this| this.right(px(150.)))
                    .child(
                        self.bar(cx)
                            .px_2()
                            .child(div().text_sm().truncate().max_w(px(260.)).child(format!("Around “{title}”")))
                            .child(
                                Button::new("graph-depth")
                                    .ghost()
                                    .small()
                                    .label(if depth == 1 { "1 step" } else { "2 steps" })
                                    .tooltip("How far around the page to show")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.depth = if this.depth == 1 { 2 } else { 1 };
                                        this.refresh(true);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("graph-whole")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Close)
                                    .tooltip("Show the whole graph")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.focus = None;
                                        this.refresh(true);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
        if let Some(ix) = self.selected {
            let id = layout.ids[ix].clone();
            let connections = self.degree[ix];
            let focused = self.focus == Some(ix);
            let open_id = id.clone();
            overlays.push(
                h_flex()
                    .absolute()
                    .bottom_4()
                    .left_0()
                    .right_0()
                    .justify_center()
                    .px_3()
                    .child(
                        self.bar(cx)
                            .pl_3()
                            .gap_2()
                            .max_w(px(520.))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .child(div().text_sm().font_medium().truncate().child(layout.titles[ix].clone()))
                                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(
                                        match connections {
                                            0 => "No connections".to_owned(),
                                            1 => "1 connection".to_owned(),
                                            n => format!("{n} connections"),
                                        },
                                    )),
                            )
                            .when(!focused, |this| {
                                this.child(Button::new("graph-around").ghost().small().label("Around it").on_click(
                                    cx.listener(move |this, _, _, cx| this.set_focus(Some(id.clone()), cx)),
                                ))
                            })
                            .child(
                                Button::new("graph-open")
                                    .primary()
                                    .small()
                                    .label("Open")
                                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(GraphEvent::Open(open_id.clone())))),
                            ),
                    )
                    .into_any_element(),
            );
        }
        overlays
    }
}

impl Render for GraphView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        self.bars.borrow_mut().clear();
        // The simulation moves on a step with every frame until it settles.
        let mut animating = false;
        if let Some(layout) = self.layout.as_mut() {
            if !layout.settled() {
                layout.tick(&self.nodes_on, &self.links_on, &self.degree);
                animating = true;
            }
        }
        if !self.fitted && self.layout.is_some() {
            if self.fit() {
                self.fitted = true;
            } else {
                animating = true; // the surface's size is known from the next frame
            }
        }
        if animating {
            window.request_animation_frame();
        }

        let header = self.render_header(compact, cx).into_any_element();
        let theme = cx.theme();
        let (muted, foreground, primary, canvas_color) =
            (theme.muted_foreground, theme.foreground, theme.primary, theme::canvas(cx));
        let empty = match &self.layout {
            None if self.loading => Some("Loading…"),
            None => Some("The graph could not be loaded."),
            Some(layout) if layout.ids.is_empty() => Some("No pages yet."),
            Some(_) if !self.nodes_on.iter().any(|on| *on) => Some("Nothing to show with these filters."),
            _ => None,
        };

        // What to draw, in surface coordinates.
        let mut lines: Vec<((f32, f32), (f32, f32), Hsla, f32)> = Vec::new();
        let mut dots: Vec<((f32, f32), f32, Hsla)> = Vec::new();
        let mut labels: Vec<AnyElement> = Vec::new();
        if let Some(layout) = &self.layout {
            let (zoom, pan) = (self.zoom, self.pan);
            let screen = |(x, y): (f32, f32)| (x * zoom + pan.0, y * zoom + pan.1);
            let center = self.hover.or(self.selected).filter(|ix| self.nodes_on[*ix]);
            let mut near: HashSet<usize> = HashSet::new();
            if let Some(center) = center {
                near.insert(center);
                for (link, _) in layout.links.iter().zip(&self.links_on).filter(|(_, on)| **on) {
                    if link.a == center {
                        near.insert(link.b);
                    } else if link.b == center {
                        near.insert(link.a);
                    }
                }
            }
            let searching = !self.matches.is_empty();
            let dimmed = center.is_some() || searching;
            for (link, _) in layout.links.iter().zip(&self.links_on).filter(|(_, on)| **on) {
                let kind = [Kind::Board, Kind::Link, Kind::Parent]
                    .into_iter()
                    .find(|kind| {
                        link.kinds.contains(kind)
                            && match kind {
                                Kind::Parent => self.show_parent,
                                Kind::Link => self.show_links,
                                Kind::Board => self.show_board,
                            }
                    })
                    .unwrap_or(Kind::Parent);
                let lit = center.is_some_and(|c| link.a == c || link.b == c);
                let color = if lit {
                    primary.opacity(0.9)
                } else if dimmed {
                    Self::kind_color(kind, cx).opacity(0.12)
                } else {
                    Self::kind_color(kind, cx)
                };
                let width = if lit { 1.8 } else { 1. } * zoom.clamp(0.6, 1.6);
                lines.push((screen(layout.pos[link.a]), screen(layout.pos[link.b]), color, width));
            }
            for (ix, &pos) in layout.pos.iter().enumerate() {
                if !self.nodes_on[ix] {
                    continue;
                }
                let at = screen(pos);
                let r = (radius(self.degree[ix]) * zoom).max(2.5);
                let important = Some(ix) == center || self.matches.contains(&ix) || self.focus == Some(ix);
                let lit = near.contains(&ix) || self.matches.contains(&ix);
                let color = if important {
                    primary
                } else if dimmed && !lit {
                    muted.opacity(0.22)
                } else if lit {
                    foreground.opacity(0.85)
                } else {
                    muted
                };
                dots.push((at, r, color));
                // Titles where there is room for them, and for what stands out.
                let room = zoom >= 0.75 || zoom >= 0.4 && self.degree[ix] >= 4;
                if room && !dimmed || lit || important {
                    let text_color = if dimmed && !lit && !important { muted.opacity(0.4) } else { foreground };
                    labels.push(
                        div()
                            .absolute()
                            .left(px(at.0 - 80.))
                            .top(px(at.1 + r + 2.))
                            .w(px(160.))
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(canvas_color.opacity(0.7))
                                    .text_size(px(11.5))
                                    .text_color(text_color)
                                    .when(important, |this| this.font_medium())
                                    .truncate()
                                    .child(layout.titles[ix].clone()),
                            )
                            .into_any_element(),
                    );
                }
            }
        }

        let bounds_cell = self.bounds.clone();
        let view = cx.entity().downgrade();
        let drawing = canvas(
            move |bounds, window, _| {
                bounds_cell.set(bounds);
                window.insert_hitbox(bounds, HitboxBehavior::Normal)
            },
            move |bounds, hitbox, window, _| {
                window.on_mouse_event(move |event: &TouchDragEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    // Buttons and dialogs over the graph keep their own taps.
                    if event.phase == TouchPhase::Started
                        && !crate::board::touch_reaches(&hitbox, event.start_position, window, cx)
                    {
                        return;
                    }
                    let taken = view.update(cx, |this, cx| this.touch_drag(event, cx)).unwrap_or(false);
                    if taken && event.phase == TouchPhase::Started {
                        window.prevent_default();
                    }
                });
                let origin = bounds.origin;
                let at = |(x, y): (f32, f32)| point(origin.x + px(x), origin.y + px(y));
                for (from, to, color, width) in &lines {
                    let mut line = PathBuilder::stroke(px(*width));
                    line.move_to(at(*from));
                    line.line_to(at(*to));
                    if let Ok(path) = line.build() {
                        window.paint_path(path, *color);
                    }
                }
                for (center, r, color) in &dots {
                    let corner = at((center.0 - r, center.1 - r));
                    window.paint_quad(
                        fill(Bounds::new(corner, size(px(r * 2.), px(r * 2.))), *color).corner_radii(px(*r)),
                    );
                }
            },
        )
        .absolute()
        .size_full();

        let zoom_bar = self.render_zoom(compact, cx).into_any_element();
        let overlays = self.render_overlays(compact, cx);
        let surface = div()
            .id("graph-surface")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(canvas_color)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| this.pressed(event.position, false, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.selected = this.node_at(event.position, REACH_MOUSE);
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.drag.is_some() {
                    if event.pressed_button == Some(MouseButton::Left) {
                        this.dragged(event.position, cx);
                    } else {
                        this.released(false, cx);
                    }
                    return;
                }
                let hover = this.node_at(event.position, REACH_MOUSE);
                if hover != this.hover {
                    this.hover = hover;
                    cx.notify();
                }
            }))
            .capture_any_mouse_up(cx.listener(|this, event: &MouseUpEvent, _, cx| {
                if event.button == MouseButton::Left && this.drag.is_some() {
                    this.released(false, cx);
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                let delta = f32::from(event.delta.pixel_delta(px(20.)).y);
                let around = this.surface_point(event.position);
                this.set_zoom(this.zoom * (delta * 0.0025).exp(), around, cx);
            }))
            .on_pinch(cx.listener(|this, event: &PinchEvent, _, cx| {
                this.drag = None;
                let around = this.surface_point(event.position);
                this.set_zoom(this.zoom * (1. + event.delta), around, cx);
            }))
            .child(drawing)
            .children(labels)
            .when_some(empty, |this, text| {
                this.child(
                    div()
                        .absolute()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(muted)
                        .child(text),
                )
            })
            .child(zoom_bar)
            .children(overlays);
        v_flex().size_full().child(header).child(surface)
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Layout, radius};
    use clown_core::{GraphEdge, GraphPage, OrgGraph};
    use std::collections::HashMap;

    fn graph(pages: usize, edges: &[(usize, usize, &str)]) -> OrgGraph {
        OrgGraph {
            pages: (0..pages)
                .map(|ix| GraphPage { id: format!("p{ix}"), title: format!("Page {ix}"), parent_id: None })
                .collect(),
            edges: edges
                .iter()
                .map(|(a, b, kind)| GraphEdge {
                    from: format!("p{a}"),
                    to: format!("p{b}"),
                    kind: (*kind).into(),
                    label: None,
                    board: None,
                })
                .collect(),
        }
    }

    fn settle(layout: &mut Layout) {
        let on = vec![true; layout.ids.len()];
        let links = vec![true; layout.links.len()];
        let mut degree = vec![0; layout.ids.len()];
        for link in &layout.links {
            degree[link.a] += 1;
            degree[link.b] += 1;
        }
        for _ in 0..400 {
            layout.tick(&on, &links, &degree);
        }
    }

    fn distance(layout: &Layout, a: usize, b: usize) -> f32 {
        ((layout.pos[a].0 - layout.pos[b].0).powi(2) + (layout.pos[a].1 - layout.pos[b].1).powi(2)).sqrt()
    }

    #[test]
    fn connections_between_two_pages_are_one_line() {
        let layout = Layout::new(
            &graph(3, &[(0, 1, "parent"), (1, 0, "wikilink"), (0, 1, "wikilink"), (2, 2, "wikilink"), (0, 9, "parent")]),
            &HashMap::new(),
        );
        assert_eq!(layout.links.len(), 1);
        assert_eq!(layout.links[0].kinds, vec![Kind::Parent, Kind::Link]);
    }

    #[test]
    fn connected_pages_settle_closer_than_the_rest() {
        let mut layout =
            Layout::new(&graph(6, &[(0, 1, "wikilink"), (1, 2, "wikilink"), (3, 4, "board_edge")]), &HashMap::new());
        settle(&mut layout);
        assert!(layout.settled());
        assert!(distance(&layout, 0, 1) < distance(&layout, 0, 4));
        assert!(distance(&layout, 3, 4) < distance(&layout, 3, 0));
        // Nothing lies on top of anything else, and nothing flew away.
        for a in 0..6 {
            for b in a + 1..6 {
                assert!(distance(&layout, a, b) > radius(1) * 2.);
            }
            assert!(layout.pos[a].0.abs() < 1000. && layout.pos[a].1.abs() < 1000.);
        }
    }

    #[test]
    fn pages_already_placed_stay_put() {
        let previous = HashMap::from([("p1".to_owned(), (500., -20.))]);
        let layout = Layout::new(&graph(2, &[]), &previous);
        assert_eq!(layout.pos[1], (500., -20.));
    }
}
