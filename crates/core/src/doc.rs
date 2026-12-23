//! The page document: a CRDT holding a page's note body and its whiteboard.
//!
//! Layout inside the Loro document (all root containers, so two clients that
//! start from an empty page never create competing containers):
//!
//! - `content` — text, the note body as markdown.
//! - `nodes` — map of node id → map of that node's fields.
//! - `edges` — map of edge id → map of that edge's fields.
//! - `strokes` — map of stroke id → map of that freehand line's fields.
//!
//! Each node field is its own map entry, so one client moving a card while
//! another edits its text merges without either change being lost.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use loro::cursor::{Cursor, Side};
use loro::{Container, ContainerID, ContainerTrait as _, ExportMode, LoroDoc, LoroMap, LoroValue, UndoManager, UpdateOptions, ValueOrContainer};
pub use loro::VersionVector;
use serde::{Deserialize, Serialize};

use crate::model::Id;
use crate::proto::{b64_decode, b64_encode};

const CONTENT: &str = "content";
const NODES: &str = "nodes";
const EDGES: &str = "edges";
const STROKES: &str = "strokes";

/// Id of the whiteboard node that shows the page's own note body. It is a
/// `Page` node whose `page_id` is the page the whiteboard belongs to.
pub const BODY_NODE: &str = "body";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// A card standing for another page.
    Page,
    /// A free-standing text note.
    Text,
}

impl NodeKind {
    fn as_str(self) -> &'static str {
        match self {
            NodeKind::Page => "page",
            NodeKind::Text => "text",
        }
    }

    fn parse(s: &str) -> Self {
        if s == "page" { NodeKind::Page } else { NodeKind::Text }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BoardNode {
    pub id: Id,
    pub kind: NodeKind,
    /// The page a `Page` card stands for.
    pub page_id: Option<Id>,
    /// Body of a `Text` node; unused for page cards.
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Name of a palette colour, e.g. `yellow`.
    pub color: Option<String>,
    /// How large the card is drawn: its text, padding and corners grow
    /// together. 1 is the usual size. `x`, `y` and `w` are on-board sizes
    /// already scaled; the content gets `w / scale` of width to lay out in.
    #[serde(default = "one")]
    pub scale: f64,
}

fn one() -> f64 {
    1.0
}

/// The smallest and largest scale a card may have.
pub const SCALE_RANGE: std::ops::RangeInclusive<f64> = 0.25..=4.0;

/// A card's scale as stored: missing or 0 (documents from before scales
/// existed) is 1, anything else is kept within [`SCALE_RANGE`].
pub fn clamp_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 { scale.clamp(*SCALE_RANGE.start(), *SCALE_RANGE.end()) } else { 1.0 }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct BoardEdge {
    pub id: Id,
    pub from: Id,
    pub to: Id,
    pub label: String,
    /// `#rrggbb`, or empty for the usual connector colour.
    #[serde(default)]
    pub color: String,
    /// The side of the `from` card the connector leaves: `top`, `right`,
    /// `bottom` or `left`, or empty for the side facing the other card.
    #[serde(default)]
    pub from_side: String,
    /// The side of the `to` card it arrives at, like `from_side`.
    #[serde(default)]
    pub to_side: String,
}

/// A freehand line drawn on a whiteboard.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Stroke {
    pub id: Id,
    /// Board coordinates, in the order they were drawn.
    pub points: Vec<(f64, f64)>,
    /// `#rrggbb`, or empty for the reader's text colour, which stays
    /// visible in light and dark themes alike.
    pub color: String,
    pub width: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Board {
    pub nodes: Vec<BoardNode>,
    pub edges: Vec<BoardEdge>,
    #[serde(default)]
    pub strokes: Vec<Stroke>,
}

// A stroke never changes after it is drawn, so its points are one value:
// "x,y x,y …" with a tenth of a pixel of precision.
fn encode_points(points: &[(f64, f64)]) -> String {
    let mut out = String::with_capacity(points.len() * 12);
    for (i, (x, y)) in points.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&format!("{:.1},{:.1}", x, y));
    }
    out
}

fn decode_points(text: &str) -> Vec<(f64, f64)> {
    text.split_whitespace()
        .filter_map(|pair| {
            let (x, y) = pair.split_once(',')?;
            Some((x.parse().ok()?, y.parse().ok()?))
        })
        .collect()
}

/// Edits this close together are undone as one step, so that undo takes
/// back a burst of typing rather than a letter.
const MERGE_MS: i64 = 700;

/// Undo and redo over a [`PageDoc`]: its note and its whiteboard alike.
pub struct History(UndoManager);

impl History {
    /// Call after each edit: later edits close to it join its step.
    pub fn edited(&mut self) {
        self.0.set_merge_interval(MERGE_MS);
    }

    /// Returns whether anything was undone.
    pub fn undo(&mut self) -> bool {
        self.0.undo().unwrap_or(false)
    }

    pub fn redo(&mut self) -> bool {
        self.0.redo().unwrap_or(false)
    }

    /// Makes every edit until [`History::group_end`] one step, however many
    /// commits it takes and however long.
    pub fn group_start(&mut self) {
        // It fails only when a group is already open, which then goes on.
        let _ = self.0.group_start();
    }

    pub fn group_end(&mut self) {
        self.0.group_end();
    }

    /// Ends the current step: the next edit starts a step of its own,
    /// however soon it comes.
    pub fn checkpoint(&mut self) {
        // Loro merges by time alone; a zero interval merges nothing.
        self.0.set_merge_interval(0);
    }
}

#[derive(Debug)]
pub struct DocError(pub String);

impl std::fmt::Display for DocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DocError {}

fn err(e: impl std::fmt::Display) -> DocError {
    DocError(e.to_string())
}

pub struct PageDoc {
    doc: LoroDoc,
}

impl Default for PageDoc {
    fn default() -> Self {
        Self::new()
    }
}

impl PageDoc {
    pub fn new() -> Self {
        Self { doc: LoroDoc::new() }
    }

    /// Loads a document from a snapshot or from concatenated updates.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DocError> {
        let this = Self::new();
        if !bytes.is_empty() {
            this.import(bytes)?;
        }
        Ok(this)
    }

    /// Merges a snapshot or update produced by any replica.
    pub fn import(&self, bytes: &[u8]) -> Result<(), DocError> {
        self.doc.import(bytes).map(|_| ()).map_err(err)
    }

    pub fn snapshot(&self) -> Vec<u8> {
        self.doc.commit();
        self.doc.export(ExportMode::Snapshot).unwrap_or_default()
    }

    pub fn version(&self) -> VersionVector {
        self.doc.oplog_vv()
    }

    /// Everything this replica has that a replica at `since` lacks. Empty when
    /// there is nothing new.
    pub fn updates_since(&self, since: &VersionVector) -> Vec<u8> {
        self.doc.commit();
        if &self.doc.oplog_vv() == since {
            return Vec::new();
        }
        self.doc.export(ExportMode::updates(since)).unwrap_or_default()
    }

    /// Undo and redo for the edits made through this replica. Edits merged
    /// in from others are never undone by it.
    pub fn history(&self) -> History {
        let mut manager = UndoManager::new(&self.doc);
        manager.set_merge_interval(MERGE_MS);
        manager.set_max_undo_steps(300);
        History(manager)
    }

    // ---- Note body ----

    pub fn text(&self) -> String {
        self.doc.get_text(CONTENT).to_string()
    }

    /// Replaces the note body with `new`, recording only the difference.
    /// Returns whether anything changed.
    pub fn set_text(&self, new: &str) -> Result<bool, DocError> {
        let text = self.doc.get_text(CONTENT);
        if text.to_string() == new {
            return Ok(false);
        }
        text.update(new, UpdateOptions::default()).map_err(err)?;
        self.doc.commit();
        Ok(true)
    }

    /// A place in the note, given in bytes, that keeps to its text while the
    /// note is edited. Other replicas find it with [`PageDoc::offset_of`].
    pub fn cursor_at(&self, offset: usize) -> Option<String> {
        let text = self.doc.get_text(CONTENT);
        let body = text.to_string();
        // Loro counts characters.
        let before = body.char_indices().take_while(|(at, _)| *at < offset).count();
        text.get_cursor(before, Side::Middle).map(|cursor| b64_encode(&cursor.encode()))
    }

    /// The note as it is now, for finding places from [`PageDoc::cursor_at`]
    /// and [`PageDoc::anchor_text`] in it.
    pub fn places(&self) -> Places<'_> {
        let body = self.text();
        let starts = body.char_indices().map(|(at, _)| at).chain([body.len()]).collect();
        Places { doc: &self.doc, note: self.doc.get_text(CONTENT).id(), body, starts }
    }

    pub fn offset_of(&self, cursor: &str) -> Option<usize> {
        self.places().offset_of(cursor)
    }

    /// The places of a piece of the note (bytes) for finding it again later:
    /// of its first and of its last character, so that text written right
    /// before or after it does not become part of it.
    pub fn anchor_text(&self, range: Range<usize>) -> Option<(String, String)> {
        let last = self.text().get(range.clone())?.char_indices().last()?.0;
        Some((self.cursor_at(range.start)?, self.cursor_at(range.start + last)?))
    }

    // ---- Whiteboard ----

    pub fn board(&self) -> Board {
        let mut board = Board::default();
        if let LoroValue::Map(nodes) = self.doc.get_map(NODES).get_deep_value() {
            for (id, value) in nodes.iter() {
                let LoroValue::Map(fields) = value else { continue };
                let string = |key: &str| fields.get(key).and_then(value_str);
                let number = |key: &str| fields.get(key).and_then(value_f64).unwrap_or(0.0);
                board.nodes.push(BoardNode {
                    id: id.clone(),
                    kind: NodeKind::parse(&string("kind").unwrap_or_default()),
                    page_id: string("page_id").filter(|s| !s.is_empty()),
                    text: string("text").unwrap_or_default(),
                    x: number("x"),
                    y: number("y"),
                    w: number("w"),
                    h: number("h"),
                    color: string("color").filter(|s| !s.is_empty()),
                    scale: clamp_scale(number("scale")),
                });
            }
        }
        if let LoroValue::Map(edges) = self.doc.get_map(EDGES).get_deep_value() {
            for (id, value) in edges.iter() {
                let LoroValue::Map(fields) = value else { continue };
                let string = |key: &str| fields.get(key).and_then(value_str).unwrap_or_default();
                board.edges.push(BoardEdge {
                    id: id.clone(),
                    from: string("from"),
                    to: string("to"),
                    label: string("label"),
                    color: string("color"),
                    from_side: string("from_side"),
                    to_side: string("to_side"),
                });
            }
        }
        if let LoroValue::Map(strokes) = self.doc.get_map(STROKES).get_deep_value() {
            for (id, value) in strokes.iter() {
                let LoroValue::Map(fields) = value else { continue };
                let points = decode_points(&fields.get("points").and_then(value_str).unwrap_or_default());
                if points.is_empty() {
                    continue;
                }
                board.strokes.push(Stroke {
                    id: id.clone(),
                    points,
                    color: fields.get("color").and_then(value_str).unwrap_or_default(),
                    width: fields.get("width").and_then(value_f64).filter(|w| *w > 0.).unwrap_or(2.),
                });
            }
        }
        // An edge whose endpoint was deleted concurrently is not shown.
        board.edges.retain(|e| {
            board.nodes.iter().any(|n| n.id == e.from) && board.nodes.iter().any(|n| n.id == e.to)
        });
        board.nodes.sort_by(|a, b| a.id.cmp(&b.id));
        board.edges.sort_by(|a, b| a.id.cmp(&b.id));
        board.strokes.sort_by(|a, b| a.id.cmp(&b.id));
        board
    }

    /// Adds a node, or overwrites the fields of an existing one that differ.
    pub fn put_node(&self, node: &BoardNode) -> Result<(), DocError> {
        let map = entry(&self.doc.get_map(NODES), &node.id)?;
        set_str(&map, "kind", node.kind.as_str())?;
        set_str(&map, "page_id", node.page_id.as_deref().unwrap_or(""))?;
        set_str(&map, "text", &node.text)?;
        set_num(&map, "x", node.x)?;
        set_num(&map, "y", node.y)?;
        set_num(&map, "w", node.w)?;
        set_num(&map, "h", node.h)?;
        set_str(&map, "color", node.color.as_deref().unwrap_or(""))?;
        set_num(&map, "scale", clamp_scale(node.scale))?;
        self.doc.commit();
        Ok(())
    }

    /// Removes a node and every edge attached to it.
    pub fn remove_node(&self, id: &str) -> Result<(), DocError> {
        let edges = self.doc.get_map(EDGES);
        for edge in self.board().edges {
            if edge.from == id || edge.to == id {
                edges.delete(&edge.id).map_err(err)?;
            }
        }
        self.doc.get_map(NODES).delete(id).map_err(err)?;
        self.doc.commit();
        Ok(())
    }

    pub fn put_edge(&self, edge: &BoardEdge) -> Result<(), DocError> {
        let map = entry(&self.doc.get_map(EDGES), &edge.id)?;
        set_str(&map, "from", &edge.from)?;
        set_str(&map, "to", &edge.to)?;
        set_str(&map, "label", &edge.label)?;
        set_str(&map, "color", &edge.color)?;
        set_str(&map, "from_side", &edge.from_side)?;
        set_str(&map, "to_side", &edge.to_side)?;
        self.doc.commit();
        Ok(())
    }

    pub fn remove_edge(&self, id: &str) -> Result<(), DocError> {
        self.doc.get_map(EDGES).delete(id).map_err(err)?;
        self.doc.commit();
        Ok(())
    }

    pub fn put_stroke(&self, stroke: &Stroke) -> Result<(), DocError> {
        let map = entry(&self.doc.get_map(STROKES), &stroke.id)?;
        set_str(&map, "points", &encode_points(&stroke.points))?;
        set_str(&map, "color", &stroke.color)?;
        set_num(&map, "width", stroke.width)?;
        self.doc.commit();
        Ok(())
    }

    pub fn remove_stroke(&self, id: &str) -> Result<(), DocError> {
        self.doc.get_map(STROKES).delete(id).map_err(err)?;
        self.doc.commit();
        Ok(())
    }

    /// Makes the whiteboard exactly `board`: what it lacks is removed, the
    /// rest is added or brought up to date.
    pub fn set_board(&self, board: &Board) -> Result<(), DocError> {
        let current = self.board();
        let edges = self.doc.get_map(EDGES);
        for edge in &current.edges {
            if !board.edges.iter().any(|e| e.id == edge.id) {
                edges.delete(&edge.id).map_err(err)?;
            }
        }
        let nodes = self.doc.get_map(NODES);
        for node in &current.nodes {
            if !board.nodes.iter().any(|n| n.id == node.id) {
                nodes.delete(&node.id).map_err(err)?;
            }
        }
        let strokes = self.doc.get_map(STROKES);
        for stroke in &current.strokes {
            if !board.strokes.iter().any(|s| s.id == stroke.id) {
                strokes.delete(&stroke.id).map_err(err)?;
            }
        }
        for node in &board.nodes {
            if !current.nodes.contains(node) {
                self.put_node(node)?;
            }
        }
        for edge in &board.edges {
            if !current.edges.contains(edge) {
                self.put_edge(edge)?;
            }
        }
        for stroke in &board.strokes {
            if !current.strokes.contains(stroke) {
                self.put_stroke(stroke)?;
            }
        }
        self.doc.commit();
        Ok(())
    }

    /// A document holding only `text` and `board`, without any history: what
    /// may be handed to someone who must not see earlier or deleted content.
    pub fn clean(text: &str, board: &Board) -> Result<Self, DocError> {
        let copy = Self::new();
        copy.set_text(text)?;
        copy.set_board(board)?;
        Ok(copy)
    }

    /// A fresh id for a node or edge, unique across replicas: it combines this
    /// replica's random peer id with a local counter.
    pub fn new_id(&self) -> Id {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{:x}{:x}x{:x}", self.doc.peer_id(), self.doc.oplog_vv().len(), n)
    }
}

fn entry(parent: &LoroMap, id: &str) -> Result<LoroMap, DocError> {
    match parent.get(id) {
        Some(ValueOrContainer::Container(Container::Map(map))) => Ok(map),
        _ => parent.insert_container(id, LoroMap::new()).map_err(err),
    }
}

// Writing a field only when it differs keeps updates small and avoids
// overwriting a concurrent change to a field this replica did not touch.
fn set_str(map: &LoroMap, key: &str, value: &str) -> Result<(), DocError> {
    let current = map.get(key).and_then(|v| match v {
        ValueOrContainer::Value(v) => value_str(&v),
        _ => None,
    });
    if current.as_deref() == Some(value) {
        return Ok(());
    }
    map.insert(key, value).map_err(err)
}

fn set_num(map: &LoroMap, key: &str, value: f64) -> Result<(), DocError> {
    let current = map.get(key).and_then(|v| match v {
        ValueOrContainer::Value(v) => value_f64(&v),
        _ => None,
    });
    if current == Some(value) {
        return Ok(());
    }
    map.insert(key, value).map_err(err)
}

fn value_str(value: &LoroValue) -> Option<String> {
    match value {
        LoroValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

fn value_f64(value: &LoroValue) -> Option<f64> {
    match value {
        LoroValue::Double(d) => Some(*d),
        LoroValue::I64(i) => Some(*i as f64),
        _ => None,
    }
}

/// A note's text at one moment, see [`PageDoc::places`].
pub struct Places<'a> {
    doc: &'a LoroDoc,
    note: ContainerID,
    body: String,
    /// Where each character starts, and where the last one ends.
    starts: Vec<usize>,
}

impl Places<'_> {
    /// Where a place is, in bytes, and whether its character was deleted.
    /// `None` when it is not a place in this note, or is in text that has
    /// not arrived here yet.
    fn find(&self, cursor: &str) -> Option<(usize, bool)> {
        let cursor = Cursor::decode(&b64_decode(cursor)?).ok()?;
        if cursor.container != self.note {
            return None;
        }
        let found = self.doc.get_cursor_pos(&cursor).ok()?;
        Some((self.starts.get(found.current.pos).copied().unwrap_or(self.body.len()), found.update.is_some()))
    }

    pub fn offset_of(&self, cursor: &str) -> Option<usize> {
        self.find(cursor).map(|(at, _)| at)
    }

    /// Where a piece of the note from [`PageDoc::anchor_text`] is now, or
    /// where text equal to its `quote` is when it was moved or the places
    /// are of another document. `None` when it was removed.
    pub fn find_text(&self, start: &str, end: &str, quote: &str) -> Option<Range<usize>> {
        /// A shorter quote is likely to be found where it was never meant.
        const TELLING: usize = 12;
        let known = self.offset_of(start).zip(self.find(end));
        if let Some((from, (last, deleted))) = known {
            // Where its last character was deleted, `last` is what follows it.
            let to = if deleted { last } else { last + self.body[last..].chars().next().map_or(0, char::len_utf8) };
            if from < to {
                return Some(from..to);
            }
        }
        if quote.is_empty() || (known.is_some() && quote.chars().count() < TELLING) {
            return None;
        }
        self.body.find(quote).map(|at| at..at + quote.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commented_piece_of_text_is_found_again() {
        let doc = PageDoc::new();
        doc.set_text("One. We ship in spring, все вместе. Two.").unwrap();
        let find = |doc: &PageDoc, (start, end): &(String, String), quote: &str| {
            doc.places().find_text(start, end, quote).map(|range| doc.text()[range].to_owned())
        };
        let quote = "We ship in spring, все вместе.";
        let at = doc.text().find(quote).unwrap();
        let anchor = doc.anchor_text(at..at + quote.len()).unwrap();
        assert_eq!(find(&doc, &anchor, quote).as_deref(), Some(quote));
        // Text right beside it is not part of it; text inside is.
        doc.set_text("One. So, We ship early in spring, все вместе.(maybe) Two.").unwrap();
        assert_eq!(find(&doc, &anchor, quote).as_deref(), Some("We ship early in spring, все вместе."));
        // Its end is cut off, then all of it.
        doc.set_text("One. So, We ship early(maybe) Two.").unwrap();
        assert_eq!(find(&doc, &anchor, quote).as_deref(), Some("We ship early"));
        doc.set_text("One. So, (maybe) Two.").unwrap();
        assert_eq!(find(&doc, &anchor, quote), None);
        // Pasted elsewhere, or in a new document, it is found by its words.
        doc.set_text(&format!("One. So, (maybe) Two. {quote}")).unwrap();
        assert_eq!(find(&doc, &anchor, quote).as_deref(), Some(quote));
        let other = PageDoc::new();
        other.set_text("Two cats").unwrap();
        assert_eq!(find(&other, &anchor, "cats").as_deref(), Some("cats"));
        assert_eq!(find(&other, &anchor, "dogs"), None);
        // A short piece that was deleted is not taken for its like elsewhere.
        other.set_text("a cat and a cat").unwrap();
        let first = other.anchor_text(2..5).unwrap();
        other.set_text("a and a cat").unwrap();
        assert_eq!(find(&other, &first, "cat"), None);
        assert_eq!(other.anchor_text(3..3), None);
    }

    #[test]
    fn a_place_in_the_note_keeps_to_its_text() {
        let ann = PageDoc::new();
        ann.set_text("Привет, blue world").unwrap();
        let bob = PageDoc::from_bytes(&ann.snapshot()).unwrap();
        let here = |doc: &PageDoc, word: &str| doc.text().find(word).unwrap();
        let blue = ann.cursor_at(here(&ann, "blue")).unwrap();
        let end = ann.cursor_at(ann.text().len()).unwrap();
        assert_eq!(bob.offset_of(&blue), Some(here(&bob, "blue")));

        // Others write before it, also in characters of several bytes.
        bob.set_text("Ну что ж. Привет, dark blue world").unwrap();
        assert_eq!(bob.offset_of(&blue), Some(here(&bob, "blue")));
        assert_eq!(bob.offset_of(&end), Some(bob.text().len()));
        // Its word goes away: it stays where the word was.
        bob.set_text("Ну что ж. Привет, world").unwrap();
        assert_eq!(bob.offset_of(&blue), Some(here(&bob, "world")));

        // Text that has not arrived yet, another container, and nonsense.
        ann.set_text("Привет, blue world and more").unwrap();
        let more = ann.cursor_at(here(&ann, "more")).unwrap();
        assert_eq!(bob.offset_of(&more), None);
        let other = ann.doc.get_text("other");
        other.insert(0, "abc").unwrap();
        ann.doc.commit();
        assert_eq!(ann.offset_of(&b64_encode(&other.get_cursor(1, Side::Middle).unwrap().encode())), None);
        assert_eq!(ann.offset_of("bm90IGEgY3Vyc29y"), None);
        assert_eq!(ann.offset_of("?"), None);
        // An empty note has one place.
        let empty = PageDoc::new();
        assert_eq!(empty.offset_of(&empty.cursor_at(0).unwrap()), Some(0));
    }

    fn node(id: &str, x: f64) -> BoardNode {
        BoardNode {
            id: id.into(),
            kind: NodeKind::Page,
            page_id: Some(format!("page-{id}")),
            text: String::new(),
            x,
            y: 0.0,
            w: 200.0,
            h: 80.0,
            color: None,
            scale: 1.0,
        }
    }

    #[test]
    fn node_scale_round_trips_and_defaults_to_one() {
        let doc = PageDoc::new();
        doc.put_node(&BoardNode { scale: 2.0, ..node("a", 0.0) }).unwrap();
        doc.put_node(&BoardNode { scale: 50.0, ..node("b", 0.0) }).unwrap();
        let board = PageDoc::from_bytes(&doc.snapshot()).unwrap().board();
        assert_eq!(board.nodes[0].scale, 2.0);
        assert_eq!(board.nodes[1].scale, 4.0, "kept within the range");

        // A node written before scales existed has no "scale" field.
        let old = PageDoc::new();
        old.put_node(&node("c", 0.0)).unwrap();
        entry(&old.doc.get_map(NODES), "c").unwrap().delete("scale").unwrap();
        old.doc.commit();
        assert_eq!(old.board().nodes[0].scale, 1.0);

        // Nor in JSON, as an older server or client would send it.
        let json = r#"{"id":"d","kind":"text","page_id":null,"text":"","x":0,"y":0,"w":100,"h":0,"color":null}"#;
        assert_eq!(serde_json::from_str::<BoardNode>(json).unwrap().scale, 1.0);
    }

    #[test]
    fn a_scale_change_and_a_text_edit_merge() {
        let a = PageDoc::new();
        a.put_node(&BoardNode { kind: NodeKind::Text, text: "Note".into(), ..node("n", 0.0) }).unwrap();
        let b = PageDoc::from_bytes(&a.snapshot()).unwrap();
        let (va, vb) = (a.version(), b.version());
        let scaled = BoardNode { scale: 1.5, w: 300.0, ..a.board().nodes[0].clone() };
        a.put_node(&scaled).unwrap();
        let edited = BoardNode { text: "Note, longer".into(), ..b.board().nodes[0].clone() };
        b.put_node(&edited).unwrap();
        b.import(&a.updates_since(&va)).unwrap();
        a.import(&b.updates_since(&vb)).unwrap();
        for doc in [&a, &b] {
            let node = &doc.board().nodes[0];
            assert_eq!((node.scale, node.w, node.text.as_str()), (1.5, 300.0, "Note, longer"));
        }
    }

    #[test]
    fn text_edits_merge_between_replicas() {
        let a = PageDoc::new();
        a.set_text("Hello world").unwrap();
        let b = PageDoc::from_bytes(&a.snapshot()).unwrap();
        assert_eq!(b.text(), "Hello world");

        let (va, vb) = (a.version(), b.version());
        a.set_text("Hello brave world").unwrap();
        b.set_text("Hello world!").unwrap();
        b.import(&a.updates_since(&va)).unwrap();
        a.import(&b.updates_since(&vb)).unwrap();
        assert_eq!(a.text(), "Hello brave world!");
        assert_eq!(a.text(), b.text());
        assert!(!a.set_text("Hello brave world!").unwrap());
        assert!(a.updates_since(&a.version()).is_empty());
    }

    #[test]
    fn board_round_trips_and_merges_fields() {
        let a = PageDoc::new();
        a.put_node(&node("n1", 10.0)).unwrap();
        a.put_node(&node("n2", 300.0)).unwrap();
        a.put_edge(&BoardEdge { id: "e1".into(), from: "n1".into(), to: "n2".into(), label: "depends on".into(), ..Default::default() })
            .unwrap();
        let b = PageDoc::from_bytes(&a.snapshot()).unwrap();
        assert_eq!(a.board(), b.board());
        assert_eq!(b.board().edges[0].label, "depends on");

        // Concurrent edits to different fields of one node both survive.
        let (va, vb) = (a.version(), b.version());
        let mut moved = node("n1", 55.0);
        a.put_node(&moved).unwrap();
        moved.x = 10.0;
        moved.color = Some("yellow".into());
        b.put_node(&moved).unwrap();
        a.import(&b.updates_since(&vb)).unwrap();
        b.import(&a.updates_since(&va)).unwrap();
        let n1 = a.board().nodes.into_iter().find(|n| n.id == "n1").unwrap();
        assert_eq!((n1.x, n1.color.as_deref()), (55.0, Some("yellow")));
        assert_eq!(a.board(), b.board());

        a.remove_node("n2").unwrap();
        let board = a.board();
        assert_eq!(board.nodes.len(), 1);
        assert!(board.edges.is_empty());
    }

    #[test]
    fn strokes_round_trip_and_merge() {
        let (a, b) = (PageDoc::new(), PageDoc::new());
        let line = Stroke { id: "s1".into(), points: vec![(0., 0.), (10.26, -3.5)], color: "#e5484d".into(), width: 4. };
        a.put_stroke(&line).unwrap();
        b.put_stroke(&Stroke { id: "s2".into(), points: vec![(1., 1.), (2., 2.)], color: String::new(), width: 2. })
            .unwrap();
        a.import(&b.snapshot()).unwrap();
        b.import(&a.snapshot()).unwrap();
        assert_eq!(a.board().strokes, b.board().strokes);
        let strokes = a.board().strokes;
        assert_eq!(strokes.len(), 2);
        // Stored to a tenth of a pixel.
        assert_eq!(strokes[0].points, vec![(0., 0.), (10.3, -3.5)]);
        assert_eq!((strokes[0].color.as_str(), strokes[0].width), ("#e5484d", 4.));
        a.remove_stroke("s1").unwrap();
        assert_eq!(a.board().strokes.len(), 1);
    }

    #[test]
    fn undo_reverts_local_edits_only() {
        let doc = PageDoc::new();
        let mut history = doc.history();
        doc.set_text("hello").unwrap();
        history.checkpoint();
        doc.put_node(&node("n1", 10.0)).unwrap();
        history.checkpoint();
        assert!(history.undo());
        assert!(doc.board().nodes.is_empty());
        assert_eq!(doc.text(), "hello");
        assert!(history.redo());
        assert_eq!(doc.board().nodes.len(), 1);

        // An edit from someone else arrives; undoing this replica's edit keeps it.
        let other = PageDoc::from_bytes(&doc.snapshot()).unwrap();
        other.set_text("hello world").unwrap();
        doc.import(&other.updates_since(&doc.version())).unwrap();
        history.checkpoint();
        doc.set_text("hello world!").unwrap();
        history.checkpoint();
        assert!(history.undo());
        assert_eq!(doc.text(), "hello world");
    }

    #[test]
    fn a_group_of_edits_is_undone_at_once() {
        let doc = PageDoc::new();
        let mut history = doc.history();
        doc.put_node(&node("n1", 10.0)).unwrap();
        history.checkpoint();
        history.group_start();
        doc.put_node(&node("n2", 20.0)).unwrap();
        doc.put_node(&node("n3", 30.0)).unwrap();
        doc.remove_node("n1").unwrap();
        history.group_end();
        history.checkpoint();
        assert!(history.undo());
        let ids: Vec<Id> = doc.board().nodes.into_iter().map(|n| n.id).collect();
        assert_eq!(ids, vec!["n1".to_owned()]);
    }

    #[test]
    fn ids_are_distinct() {
        let doc = PageDoc::new();
        assert_ne!(doc.new_id(), doc.new_id());
    }
}
