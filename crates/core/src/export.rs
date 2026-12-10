//! Turning pages into plain markdown files: safe file names, relative links,
//! front matter, and a page's whiteboard notes written into its file in the
//! order the whiteboard's connectors give.
//!
//! The server uses this to export an organization as a zip; it lives here so
//! that a client writing markdown files of its own can do the same.

use std::collections::{HashMap, HashSet};

use crate::doc::{BODY_NODE, Board, BoardNode, NodeKind};
use crate::model::PageMeta;

/// The longest file name stem written, in bytes, leaving room for ` (12)`
/// and `.md` under the 255 bytes most file systems allow.
const MAX_STEM: usize = 120;

/// Names Windows will not give a file, whatever the extension.
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
    "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A page title made into a file name (without extension) that every common
/// file system accepts: characters Windows forbids and control characters
/// become `-`, leading dots (hidden files) and trailing dots and spaces go,
/// reserved device names get a `-` appended, and it is cut to 120 bytes.
/// An empty result is `Untitled`.
pub fn file_stem(title: &str) -> String {
    let replaced: String = title
        .chars()
        .map(|c| if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '-' } else { c })
        .collect();
    let mut stem = replaced.trim().trim_start_matches('.').trim_start().to_owned();
    if stem.len() > MAX_STEM {
        let mut cut = MAX_STEM;
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        stem.truncate(cut);
    }
    let stem = stem.trim_end_matches(['.', ' ']).to_owned();
    if stem.is_empty() {
        return "Untitled".to_owned();
    }
    let base = stem.split('.').next().unwrap_or("");
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(base)) { format!("{stem}-") } else { stem }
}

/// File stems for sibling pages, in the order given: each title made safe
/// with [`file_stem`], with ` (2)`, ` (3)` … added where two would clash.
/// Names are compared without regard to case, since Windows and macOS do the
/// same; `taken` holds names already used in the folder. A page takes two
/// names, `<stem>.md` for its file and `<stem>` for the folder of its
/// sub-pages, and neither may clash with another page's.
pub fn sibling_stems(titles: &[&str], taken: &[&str]) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    let take = |name: &str, used: &mut HashSet<String>| {
        let (folder, file) = (name.to_lowercase(), format!("{}.md", name.to_lowercase()));
        if used.contains(&folder) || used.contains(&file) {
            return false;
        }
        used.insert(folder);
        used.insert(file);
        true
    };
    for name in taken {
        take(name, &mut used);
    }
    titles
        .iter()
        .map(|title| {
            let stem = file_stem(title);
            let mut name = stem.clone();
            let mut n = 2;
            while !take(&name, &mut used) {
                name = format!("{stem} ({n})");
                n += 1;
            }
            name
        })
        .collect()
}

/// The path of `to` as seen from the folder holding `from`. Both are paths
/// from the same root, with `/` between folders.
pub fn relative_path(from: &str, to: &str) -> String {
    let from_dirs: Vec<&str> = from.split('/').collect();
    let from_dirs = &from_dirs[..from_dirs.len() - 1];
    let to_parts: Vec<&str> = to.split('/').collect();
    let shared = from_dirs
        .iter()
        .zip(&to_parts[..to_parts.len() - 1])
        .take_while(|(a, b)| a == b)
        .count();
    let mut out: Vec<&str> = vec![".."; from_dirs.len() - shared];
    out.extend(&to_parts[shared..]);
    out.join("/")
}

/// A path written as a markdown link destination: in angle brackets when it
/// holds spaces or brackets, which would otherwise end the destination.
pub fn link_destination(path: &str) -> String {
    if path.contains([' ', '(', ')', '<', '>']) { format!("<{path}>") } else { path.to_owned() }
}

/// Rewrites the destination of every inline markdown link and image,
/// `[text](destination "title")`, outside code. `rewrite` gets each
/// destination and returns its replacement, written as is, or `None` to
/// keep it. Wikilinks and everything else are left alone.
pub fn rewrite_destinations(markdown: &str, mut rewrite: impl FnMut(&str) -> Option<String>) -> String {
    let bytes = markdown.as_bytes();
    let mut out = String::with_capacity(markdown.len());
    let mut copied = 0;
    let mut i = 0;
    let mut line_start = true;
    let mut fence: Option<(u8, usize)> = None;
    while i < bytes.len() {
        if line_start {
            line_start = false;
            let mut j = i;
            while j < bytes.len() && j - i < 3 && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'`' || bytes[j] == b'~') {
                let ch = bytes[j];
                let run = bytes[j..].iter().take_while(|&&c| c == ch).count();
                if run >= 3 {
                    match fence {
                        None => fence = Some((ch, run)),
                        Some((open, len)) if open == ch && run >= len => fence = None,
                        _ => {}
                    }
                    i = line_end(bytes, j);
                    continue;
                }
            }
        }
        if fence.is_some() {
            i = line_end(bytes, i);
            if i < bytes.len() {
                i += 1;
                line_start = true;
            }
            continue;
        }
        match bytes[i] {
            b'\n' => {
                line_start = true;
                i += 1;
            }
            b'\\' => i += 2,
            b'`' => {
                let run = bytes[i..].iter().take_while(|&&c| c == b'`').count();
                let end = line_end(bytes, i);
                let mut j = i + run;
                let mut closed = None;
                while j < end {
                    if bytes[j] == b'`' {
                        let r = bytes[j..end].iter().take_while(|&&c| c == b'`').count();
                        if r == run {
                            closed = Some(j + r);
                            break;
                        }
                        j += r;
                    } else {
                        j += 1;
                    }
                }
                i = closed.unwrap_or(i + run);
            }
            b']' if bytes.get(i + 1) == Some(&b'(') => {
                let (start, end) = destination_span(bytes, i + 2);
                if end > start
                    && let Some(new) = rewrite(markdown[start..end].trim_start_matches('<').trim_end_matches('>'))
                {
                    out.push_str(&markdown[copied..start]);
                    out.push_str(&new);
                    copied = end;
                }
                i = end.max(i + 2);
            }
            _ => i += 1,
        }
    }
    out.push_str(&markdown[copied..]);
    out
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(bytes.len(), |p| from + p)
}

/// The byte range of a link destination starting at `from` (just after
/// `](`), including its angle brackets if it has them.
fn destination_span(bytes: &[u8], from: usize) -> (usize, usize) {
    let mut start = from;
    while start < bytes.len() && bytes[start] == b' ' {
        start += 1;
    }
    let end_line = line_end(bytes, start);
    if bytes.get(start) == Some(&b'<') {
        return match bytes[start..end_line].iter().position(|&c| c == b'>') {
            Some(p) => (start, start + p + 1),
            None => (start, start),
        };
    }
    // A bare destination ends at a space or at the `)` that balances it.
    let mut depth = 0;
    let mut end = start;
    while end < end_line {
        match bytes[end] {
            b'\\' => end += 1,
            b'(' => depth += 1,
            b')' if depth == 0 => break,
            b')' => depth -= 1,
            c if c.is_ascii_whitespace() => break,
            _ => {}
        }
        end += 1;
    }
    (start, end.min(end_line))
}

/// A time in milliseconds since 1970 as `2026-12-10T12:00:00Z`.
pub fn iso_time(ms: i64) -> String {
    let [year, month, day, hour, minute, second] = utc_fields(ms);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// A time in milliseconds since 1970 as year, month, day, hour, minute and
/// second in UTC.
pub fn utc_fields(ms: i64) -> [i64; 6] {
    let secs = ms.div_euclid(1000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    [year, month, day, rest / 3600, rest / 60 % 60, rest % 60]
}

/// The YAML front matter a page's markdown file starts with. Strings are
/// written JSON-quoted, which YAML reads as they are.
pub fn front_matter(meta: &PageMeta) -> String {
    let quote = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let mut out = format!("---\ntitle: {}\n", quote(&meta.title));
    if let Some(icon) = meta.icon.as_deref().filter(|i| !i.is_empty()) {
        out.push_str(&format!("icon: {}\n", quote(icon)));
    }
    if meta.whiteboard {
        out.push_str("whiteboard: true\n");
    }
    out.push_str(&format!("created: {}\nupdated: {}\n---\n", iso_time(meta.created_at), iso_time(meta.updated_at)));
    out
}

/// A card of a whiteboard as it comes in the page's markdown file.
#[derive(Debug, Clone, PartialEq)]
pub struct Reached<'a> {
    pub node: &'a BoardNode,
    /// The label of the connector the card was reached by, if it has one.
    pub label: Option<&'a str>,
}

/// Whether `node` is the card showing the page's own note.
fn is_page_card(node: &BoardNode, page_id: &str) -> bool {
    node.id == BODY_NODE || (node.kind == NodeKind::Page && node.page_id.as_deref() == Some(page_id))
}

/// The cards of `board` other than the page's own, in the order they are
/// written after the page's note:
///
/// 1. depth-first from the page's own card along connectors in their arrow
///    direction, the targets of a card top to bottom, then left to right;
/// 2. then cards that are connected but not reached that way, starting from
///    those no connector points to (in position order), walking the same way;
/// 3. then whatever is still left of the connected cards (cycles nothing
///    leads into), in position order;
/// 4. then cards with no connectors, in position order.
///
/// Each card comes once, the first time it is reached.
pub fn card_order<'a>(board: &'a Board, page_id: &str) -> Vec<Reached<'a>> {
    let index: HashMap<&str, &BoardNode> = board.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let by_position = |a: &&BoardNode, b: &&BoardNode| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x));

    // Outgoing connectors of each card, by where their target is.
    let mut outgoing: HashMap<&str, Vec<(&BoardNode, &str)>> = HashMap::new();
    let mut connected: HashSet<&str> = HashSet::new();
    let mut pointed_to: HashSet<&str> = HashSet::new();
    for edge in &board.edges {
        let (Some(from), Some(to)) = (index.get(edge.from.as_str()), index.get(edge.to.as_str())) else {
            continue;
        };
        outgoing.entry(from.id.as_str()).or_default().push((to, edge.label.as_str()));
        connected.extend([from.id.as_str(), to.id.as_str()]);
        pointed_to.insert(to.id.as_str());
    }
    for targets in outgoing.values_mut() {
        targets.sort_by(|a, b| by_position(&a.0, &b.0));
    }

    let mut seen: HashSet<&str> = HashSet::new();
    let mut order = Vec::new();
    let walk = |start: &'a BoardNode, seen: &mut HashSet<&'a str>, order: &mut Vec<Reached<'a>>| {
        // Depth-first with an explicit stack, so a long chain cannot
        // overflow; targets are pushed in reverse to come out in order.
        let mut stack: Vec<(&'a BoardNode, Option<&'a str>)> = vec![(start, None)];
        while let Some((node, label)) = stack.pop() {
            if !seen.insert(node.id.as_str()) {
                continue;
            }
            if !is_page_card(node, page_id) {
                order.push(Reached { node, label: label.map(str::trim).filter(|l| !l.is_empty()) });
            }
            if let Some(targets) = outgoing.get(node.id.as_str()) {
                for (target, label) in targets.iter().rev() {
                    if !seen.contains(target.id.as_str()) {
                        stack.push((*target, Some(*label)));
                    }
                }
            }
        }
    };

    let mut sorted: Vec<&BoardNode> = board.nodes.iter().collect();
    sorted.sort_by(by_position);
    for node in sorted.iter().filter(|n| is_page_card(n, page_id)) {
        walk(node, &mut seen, &mut order);
    }
    for node in sorted.iter().filter(|n| connected.contains(n.id.as_str()) && !pointed_to.contains(n.id.as_str())) {
        walk(node, &mut seen, &mut order);
    }
    for node in sorted.iter().filter(|n| connected.contains(n.id.as_str())) {
        walk(node, &mut seen, &mut order);
    }
    for node in &sorted {
        if seen.insert(node.id.as_str()) && !is_page_card(node, page_id) {
            order.push(Reached { node, label: None });
        }
    }
    order
}

/// A page as one markdown document: its own note `text`, then each card of
/// its whiteboard in [`card_order`], as `card` writes it, separated by
/// thematic breaks. A connector's label comes in italics before the card it
/// leads to. Empty cards are left out; freehand lines have no markdown form.
pub fn flatten_page(text: &str, board: &Board, page_id: &str, mut card: impl FnMut(&BoardNode) -> String) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !text.trim().is_empty() {
        parts.push(text.trim_end().to_owned());
    }
    for reached in card_order(board, page_id) {
        let body = card(reached.node);
        let body = body.trim_end();
        if body.trim().is_empty() {
            continue;
        }
        parts.push(match reached.label {
            Some(label) => format!("*{}*\n\n{body}", escape_inline(label)),
            None => body.to_owned(),
        });
    }
    let mut out = parts.join("\n\n---\n\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// A connector's label as one line of plain markdown text.
fn escape_inline(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        if matches!(c, '*' | '_' | '`' | '[' | ']' | '\\' | '<') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::BoardEdge;

    fn text(id: &str, text: &str, x: f64, y: f64) -> BoardNode {
        BoardNode {
            id: id.into(),
            kind: NodeKind::Text,
            page_id: None,
            text: text.into(),
            x,
            y,
            w: 200.,
            h: 100.,
            color: None,
            scale: 1.0,
        }
    }

    fn body(x: f64, y: f64) -> BoardNode {
        BoardNode { id: BODY_NODE.into(), kind: NodeKind::Page, page_id: Some("p".into()), ..text("", "", x, y) }
    }

    fn edge(from: &str, to: &str, label: &str) -> BoardEdge {
        BoardEdge { id: format!("{from}-{to}"), from: from.into(), to: to.into(), label: label.into(), ..Default::default() }
    }

    fn flat(board: &Board) -> String {
        flatten_page("Overview", board, "p", |n| n.text.clone())
    }

    #[test]
    fn the_plans_example_reads_in_connector_order() {
        let board = Board {
            nodes: vec![
                text("d", "D", 0., -500.),
                text("c", "C", 300., 400.),
                text("b", "B", 600., 100.),
                text("a", "A", 300., 100.),
                body(0., 0.),
            ],
            edges: vec![edge("body", "c", ""), edge("a", "b", ""), edge("body", "a", "first")],
            strokes: Vec::new(),
        };
        assert_eq!(flat(&board), "Overview\n\n---\n\n*first*\n\nA\n\n---\n\nB\n\n---\n\nC\n\n---\n\nD\n");
    }

    #[test]
    fn cycles_stop_at_a_card_already_written() {
        let board = Board {
            nodes: vec![body(0., 0.), text("a", "A", 0., 100.), text("b", "B", 0., 200.)],
            edges: vec![edge("body", "a", ""), edge("a", "b", ""), edge("b", "a", "back"), edge("b", "body", "")],
            strokes: Vec::new(),
        };
        assert_eq!(flat(&board), "Overview\n\n---\n\nA\n\n---\n\nB\n");
    }

    #[test]
    fn unreachable_groups_start_where_nothing_points() {
        let board = Board {
            nodes: vec![
                body(0., 0.),
                text("lone", "Lone", 0., -100.),
                // y -> x, where x is higher up but has an arrow into it.
                text("x", "X", 500., 0.),
                text("y", "Y", 500., 300.),
                // A cycle nothing leads into.
                text("p1", "P1", 900., 50.),
                text("p2", "P2", 900., 10.),
            ],
            edges: vec![edge("y", "x", "then"), edge("p1", "p2", ""), edge("p2", "p1", "")],
            strokes: Vec::new(),
        };
        let order: Vec<&str> = card_order(&board, "p").iter().map(|r| r.node.id.as_str()).collect();
        assert_eq!(order, ["y", "x", "p2", "p1", "lone"]);
        assert_eq!(flat(&board), "Overview\n\n---\n\nY\n\n---\n\n*then*\n\nX\n\n---\n\nP2\n\n---\n\nP1\n\n---\n\nLone\n");
    }

    #[test]
    fn a_page_card_for_the_page_itself_is_its_note() {
        let mut own = text("own", "", 0., 0.);
        own.kind = NodeKind::Page;
        own.page_id = Some("p".into());
        let board = Board {
            nodes: vec![own, text("a", "A", 0., 100.), text("empty", "  ", 0., 200.)],
            edges: vec![edge("own", "a", "")],
            strokes: Vec::new(),
        };
        assert_eq!(flatten_page("", &board, "p", |n| n.text.clone()), "A\n");
    }

    #[test]
    fn file_stems_are_safe_everywhere() {
        assert_eq!(file_stem("a/b\\c:d*e?f\"g<h>i|j"), "a-b-c-d-e-f-g-h-i-j");
        assert_eq!(file_stem("tab\there"), "tab-here");
        assert_eq!(file_stem("  Notes...  "), "Notes");
        assert_eq!(file_stem(".hidden"), "hidden");
        assert_eq!(file_stem(""), "Untitled");
        assert_eq!(file_stem(" ... "), "Untitled");
        assert_eq!(file_stem("con"), "con-");
        assert_eq!(file_stem("NUL.txt"), "NUL.txt-");
        assert_eq!(file_stem("Console"), "Console");
        let long = "ж".repeat(100);
        let stem = file_stem(&long);
        assert!(stem.len() <= MAX_STEM && stem.chars().all(|c| c == 'ж'));
    }

    #[test]
    fn sibling_names_never_clash() {
        assert_eq!(
            sibling_stems(&["Spec", "spec", "Spec", "", "", "assets"], &["assets"]),
            ["Spec", "spec (2)", "Spec (3)", "Untitled", "Untitled (2)", "assets (2)"]
        );
        // "X.md" would be both a page's file and another page's folder.
        assert_eq!(sibling_stems(&["X", "X.md"], &[]), ["X", "X.md (2)"]);
        assert_eq!(sibling_stems(&["X.md", "X"], &[]), ["X.md", "X (2)"]);
    }

    #[test]
    fn relative_paths_climb_and_descend() {
        assert_eq!(relative_path("A.md", "B.md"), "B.md");
        assert_eq!(relative_path("A/B.md", "C.md"), "../C.md");
        assert_eq!(relative_path("A/B/C.md", "assets/x.png"), "../../assets/x.png");
        assert_eq!(relative_path("A.md", "A/B.md"), "A/B.md");
        assert_eq!(relative_path("A/B.md", "A/C/D.md"), "C/D.md");
        assert_eq!(link_destination("My page.md"), "<My page.md>");
        assert_eq!(link_destination("x.md"), "x.md");
    }

    #[test]
    fn destinations_are_rewritten_outside_code_only() {
        let source = "See [it](page:abc) and ![pic](/api/blobs/b1/p.png \"t\").\n\
                      `[no](page:abc)`\n```\n[no](page:abc)\n```\n[[Wiki]] [x](<page:abc>) [k](https://e.com/(a))";
        let out = rewrite_destinations(source, |dest| match dest {
            "page:abc" => Some("<A page.md>".into()),
            "/api/blobs/b1/p.png" => Some("assets/b1-p.png".into()),
            _ => None,
        });
        assert_eq!(
            out,
            "See [it](<A page.md>) and ![pic](assets/b1-p.png \"t\").\n\
             `[no](page:abc)`\n```\n[no](page:abc)\n```\n[[Wiki]] [x](<A page.md>) [k](https://e.com/(a))"
        );
    }

    #[test]
    fn front_matter_quotes_and_dates() {
        let meta = PageMeta {
            id: "p".into(),
            org_id: "o".into(),
            parent_id: None,
            position: 0.,
            title: "A \"quoted\": title".into(),
            icon: Some("📄".into()),
            whiteboard: true,
            created_at: 1_765_368_000_000,
            updated_at: 0,
        };
        assert_eq!(
            front_matter(&meta),
            "---\ntitle: \"A \\\"quoted\\\": title\"\nicon: \"📄\"\nwhiteboard: true\n\
             created: 2025-12-10T12:00:00Z\nupdated: 1970-01-01T00:00:00Z\n---\n"
        );
        assert_eq!(iso_time(951_782_400_000), "2000-02-29T00:00:00Z");
    }
}
