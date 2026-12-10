//! Relations, the page graph and search, computed from the pages and their
//! documents in memory: what a local workspace uses where a server asks
//! SQLite. The answers match the server's (`store.rs`), whose tests these
//! functions' tests repeat.

use std::collections::{HashMap, HashSet};

use crate::doc::{Board, NodeKind};
use crate::links::{LinkTarget, ParsedLink, normalize_title, parse_links};
use crate::model::{GraphEdge, GraphPage, Id, LinkKind, OrgGraph, PageBrief, PageMeta, PageRelations, Relation, SearchHit};

/// What relations and search read from one page's document.
#[derive(Clone, Debug, Default)]
pub struct PageContent {
    pub text: String,
    pub links: Vec<ParsedLink>,
    pub board: Board,
}

impl PageContent {
    pub fn new(text: String, board: Board) -> Self {
        Self { links: parse_links(&text), text, board }
    }

    /// Everything relations are built from: when it is unchanged after an
    /// edit, the page's relations are too.
    pub fn signature(&self) -> String {
        let mut sig = String::new();
        for link in &self.links {
            match &link.target {
                LinkTarget::Id(id) => sig.push_str(&format!("i:{id}\n")),
                LinkTarget::Title(title) => sig.push_str(&format!("t:{}\n", normalize_title(title))),
            }
        }
        for node in &self.board.nodes {
            sig.push_str(&format!("n:{}:{:?}:{:?}:{}\n", node.id, node.kind, node.page_id, node.text));
        }
        for edge in &self.board.edges {
            sig.push_str(&format!("e:{}:{}:{}:{}\n", edge.id, edge.from, edge.to, edge.label));
        }
        sig
    }
}

/// The live pages of a workspace with their content, indexed for lookups.
pub struct Corpus<'a> {
    pages: &'a [PageMeta],
    content: &'a HashMap<Id, PageContent>,
    by_id: HashMap<&'a str, &'a PageMeta>,
    /// Normalized title → the oldest page with it, as the server resolves.
    by_title: HashMap<String, &'a PageMeta>,
}

/// An empty page's content, for pages whose document is not loaded.
static EMPTY: std::sync::LazyLock<PageContent> = std::sync::LazyLock::new(PageContent::default);

impl<'a> Corpus<'a> {
    /// `pages` are the live pages (none in the trash); `content` may also
    /// hold trashed pages, which are ignored.
    pub fn new(pages: &'a [PageMeta], content: &'a HashMap<Id, PageContent>) -> Self {
        let by_id = pages.iter().map(|page| (page.id.as_str(), page)).collect();
        let mut by_title: HashMap<String, &PageMeta> = HashMap::new();
        for page in pages {
            let entry = by_title.entry(normalize_title(&page.title)).or_insert(page);
            if (page.created_at, &page.id) < (entry.created_at, &entry.id) {
                *entry = page;
            }
        }
        Self { pages, content, by_id, by_title }
    }

    fn content(&self, id: &str) -> &PageContent {
        self.content.get(id).unwrap_or(&EMPTY)
    }

    fn brief(&self, id: &str) -> Option<PageBrief> {
        self.by_id.get(id).map(|page| PageBrief { id: page.id.clone(), title: page.title.clone() })
    }

    fn resolve_title(&self, title: &str) -> Option<&'a PageMeta> {
        self.by_title.get(&normalize_title(title)).copied()
    }

    /// The page a link points at, if it exists and is live.
    fn resolve(&self, link: &ParsedLink) -> Option<PageBrief> {
        match &link.target {
            LinkTarget::Id(id) => self.brief(id),
            LinkTarget::Title(title) => {
                self.resolve_title(title).map(|page| PageBrief { id: page.id.clone(), title: page.title.clone() })
            }
        }
    }

    /// Pages whose note links to `title` by name.
    pub fn pages_linking_to_title(&self, title: &str) -> Vec<Id> {
        let key = normalize_title(title);
        self.pages
            .iter()
            .filter(|page| {
                self.content(&page.id).links.iter().any(|link| match &link.target {
                    LinkTarget::Title(t) => normalize_title(t) == key,
                    LinkTarget::Id(_) => false,
                })
            })
            .map(|page| page.id.clone())
            .collect()
    }

    pub fn relations(&self, page: &PageMeta) -> PageRelations {
        let mut rel = PageRelations::default();
        let mut cursor = page.parent_id.as_deref();
        while let Some(id) = cursor {
            let Some(parent) = self.by_id.get(id) else { break };
            rel.ancestors.push(PageBrief { id: parent.id.clone(), title: parent.title.clone() });
            cursor = parent.parent_id.as_deref();
        }
        rel.ancestors.reverse();
        let mut children: Vec<&PageMeta> =
            self.pages.iter().filter(|p| p.parent_id.as_deref() == Some(page.id.as_str())).collect();
        children.sort_by(|a, b| a.position.total_cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
        rel.children = children.into_iter().map(|p| PageBrief { id: p.id.clone(), title: p.title.clone() }).collect();

        // Links written in this page's note.
        let mut seen = HashSet::new();
        let mut written = HashSet::new();
        for link in &self.content(&page.id).links {
            let (key, raw) = match &link.target {
                LinkTarget::Id(id) => ((true, id.clone()), link.alias.clone().unwrap_or_default()),
                LinkTarget::Title(title) => ((false, normalize_title(title)), title.clone()),
            };
            if !written.insert(key.clone()) {
                continue;
            }
            let resolved = self.resolve(link);
            let seen_key = resolved.as_ref().map_or_else(|| format!("?{}", key.1), |p| p.id.clone());
            if !seen.insert(seen_key) {
                continue;
            }
            rel.outgoing.push(Relation {
                kind: LinkKind::Wikilink,
                target_title: resolved.is_none().then_some(raw),
                page: resolved,
                label: None,
                board: None,
            });
        }

        // Links in other pages' notes that point here.
        let names_this_page = self.resolve_title(&page.title).is_some_and(|p| p.id == page.id);
        let title_key = normalize_title(&page.title);
        let mut sources: Vec<&PageMeta> = self
            .pages
            .iter()
            .filter(|other| other.id != page.id)
            .filter(|other| {
                self.content(&other.id).links.iter().any(|link| match &link.target {
                    LinkTarget::Id(id) => *id == page.id,
                    LinkTarget::Title(title) => names_this_page && normalize_title(title) == title_key,
                })
            })
            .collect();
        sources.sort_by(|a, b| a.title.cmp(&b.title));
        rel.incoming.extend(sources.into_iter().map(|source| Relation {
            kind: LinkKind::Wikilink,
            page: Some(PageBrief { id: source.id.clone(), title: source.title.clone() }),
            target_title: None,
            label: None,
            board: None,
        }));

        // Cards on this page's own whiteboard.
        let this = PageBrief { id: page.id.clone(), title: page.title.clone() };
        let mut cards = HashSet::new();
        for node in &self.content(&page.id).board.nodes {
            let Some(card) = node.page_id.as_deref().filter(|id| node.kind == NodeKind::Page && *id != page.id) else {
                continue;
            };
            if cards.insert(card)
                && let Some(card) = self.brief(card)
            {
                rel.outgoing.push(Relation {
                    kind: LinkKind::BoardCard,
                    page: Some(card),
                    target_title: None,
                    label: None,
                    board: Some(this.clone()),
                });
            }
        }

        // Whiteboards of other pages that show this page as a card.
        for board_page in self.pages {
            if board_page.id == page.id {
                continue;
            }
            let shows = self.content(&board_page.id).board.nodes.iter().any(|node| {
                node.kind == NodeKind::Page && node.page_id.as_deref() == Some(page.id.as_str())
            });
            if shows {
                let board = PageBrief { id: board_page.id.clone(), title: board_page.title.clone() };
                rel.incoming.push(Relation {
                    kind: LinkKind::BoardCard,
                    page: Some(board.clone()),
                    target_title: None,
                    label: None,
                    board: Some(board),
                });
            }
        }

        // Connectors on any whiteboard that start or end at a card of this page.
        let mut boards: Vec<&PageMeta> = self.pages.iter().collect();
        boards.sort_by(|a, b| a.id.cmp(&b.id));
        for board_page in boards {
            let board = &self.content(&board_page.id).board;
            let node = |id: &str| board.nodes.iter().find(|n| n.id == id);
            let mut edges: Vec<_> = board.edges.iter().collect();
            edges.sort_by(|a, b| a.id.cmp(&b.id));
            let brief = PageBrief { id: board_page.id.clone(), title: board_page.title.clone() };
            for edge in edges {
                let (Some(from), Some(to)) = (node(&edge.from), node(&edge.to)) else { continue };
                let label = Some(edge.label.clone()).filter(|l| !l.is_empty());
                let other_end = |other: &crate::doc::BoardNode| -> Option<Relation> {
                    let found = other.page_id.as_deref().and_then(|id| self.brief(id));
                    if other.page_id.is_some() && found.is_none() {
                        return None; // the other card's page was deleted
                    }
                    Some(Relation {
                        kind: LinkKind::BoardEdge,
                        target_title: found.is_none().then(|| other.text.clone()),
                        page: found,
                        label: label.clone(),
                        board: Some(brief.clone()),
                    })
                };
                if from.page_id.as_deref() == Some(page.id.as_str())
                    && let Some(relation) = other_end(to)
                {
                    rel.outgoing.push(relation);
                }
                if to.page_id.as_deref() == Some(page.id.as_str())
                    && let Some(relation) = other_end(from)
                {
                    rel.incoming.push(relation);
                }
            }
        }
        rel
    }

    /// Every page and every connection between two pages.
    pub fn graph(&self) -> OrgGraph {
        let mut graph = OrgGraph::default();
        for page in self.pages {
            graph.pages.push(GraphPage { id: page.id.clone(), title: page.title.clone(), parent_id: page.parent_id.clone() });
            if let Some(parent) = &page.parent_id {
                graph.edges.push(GraphEdge {
                    from: parent.clone(),
                    to: page.id.clone(),
                    kind: "parent".into(),
                    label: None,
                    board: None,
                });
            }
        }
        let mut seen = HashSet::new();
        for page in self.pages {
            for link in &self.content(&page.id).links {
                if let Some(to) = self.resolve(link)
                    && seen.insert((page.id.clone(), to.id.clone()))
                {
                    graph.edges.push(GraphEdge {
                        from: page.id.clone(),
                        to: to.id,
                        kind: "wikilink".into(),
                        label: None,
                        board: None,
                    });
                }
            }
        }
        for page in self.pages {
            let board = &self.content(&page.id).board;
            let mut cards = HashSet::new();
            for node in &board.nodes {
                if let Some(card) = node.page_id.as_deref().filter(|_| node.kind == NodeKind::Page)
                    && card != page.id
                    && self.by_id.contains_key(card)
                    && cards.insert(card)
                {
                    graph.edges.push(GraphEdge {
                        from: page.id.clone(),
                        to: card.to_owned(),
                        kind: "board_card".into(),
                        label: None,
                        board: Some(page.id.clone()),
                    });
                }
            }
            for edge in &board.edges {
                let end = |id: &str| board.nodes.iter().find(|n| n.id == id).and_then(|n| n.page_id.clone());
                if let (Some(from), Some(to)) = (end(&edge.from), end(&edge.to))
                    && self.by_id.contains_key(from.as_str())
                    && self.by_id.contains_key(to.as_str())
                {
                    graph.edges.push(GraphEdge {
                        from,
                        to,
                        kind: "board_edge".into(),
                        label: Some(edge.label.clone()).filter(|l| !l.is_empty()),
                        board: Some(page.id.clone()),
                    });
                }
            }
        }
        graph
    }

    /// Pages whose title or note contains `query`, ignoring case in any
    /// script: title matches first, then the most recently changed.
    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<(bool, i64, &PageMeta)> = self
            .pages
            .iter()
            .filter_map(|page| {
                let in_title = normalize_title(&page.title).contains(&needle);
                (in_title || self.content(&page.id).text.to_lowercase().contains(&needle))
                    .then_some((in_title, page.updated_at, page))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        hits.into_iter()
            .take(limit)
            .map(|(_, _, page)| SearchHit {
                snippet: snippet(&self.content(&page.id).text, &needle),
                page: PageBrief { id: page.id.clone(), title: page.title.clone() },
            })
            .collect()
    }
}

/// A short excerpt of `text` around the first occurrence of `needle`
/// (already lowercased), or the start of the text when only the title matched.
pub fn snippet(text: &str, needle: &str) -> String {
    const BEFORE: usize = 40;
    const LENGTH: usize = 160;
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase().next()).collect();
    let pattern: Vec<char> = needle.chars().collect();
    let hit = if pattern.is_empty() || lower.len() < pattern.len() {
        None
    } else {
        lower.windows(pattern.len()).position(|w| w == pattern.as_slice())
    };
    let start = hit.map_or(0, |at| at.saturating_sub(BEFORE));
    let end = (start + LENGTH).min(chars.len());
    let mut out: String = chars[start..end].iter().collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        out.insert(0, '…');
    }
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{BoardEdge, BoardNode};

    fn page(id: &str, title: &str, created_at: i64) -> PageMeta {
        PageMeta {
            id: id.into(),
            org_id: "ws".into(),
            parent_id: None,
            position: created_at as f64,
            title: title.into(),
            icon: None,
            whiteboard: false,
            created_at,
            updated_at: created_at,
        }
    }

    #[test]
    fn relations_from_links_and_boards() {
        let (a, b, c) = (page("a", "Alpha", 1), page("b", "Beta", 2), page("c", "Gamma", 3));
        let mut pages = vec![a.clone(), b.clone(), c.clone()];
        let mut content = HashMap::new();
        content.insert(
            "a".to_owned(),
            PageContent::new("See [[beta]], [[Missing]] and [g](page:c). [[Beta]] again.".into(), Board::default()),
        );
        // Editing words leaves the signature as it was; a new link changes it.
        let sig = |text: &str| PageContent::new(text.into(), Board::default()).signature();
        assert_eq!(sig("Read [[Beta]] now"), sig("Later, [[ beta]]."));
        assert_ne!(sig("Read [[Beta]] now"), sig("Read [[Beta]] and [[Gamma]]"));

        let corpus = Corpus::new(&pages, &content);
        let rel = corpus.relations(&a);
        let out: Vec<_> = rel
            .outgoing
            .iter()
            .map(|r| (r.page.as_ref().map(|p| p.title.as_str()), r.target_title.as_deref()))
            .collect();
        assert_eq!(out, [(Some("Beta"), None), (None, Some("Missing")), (Some("Gamma"), None)]);
        assert_eq!(corpus.relations(&b).incoming[0].page.as_ref().unwrap().title, "Alpha");
        assert_eq!(corpus.pages_linking_to_title("BETA"), vec!["a".to_owned()]);

        // A dangling link resolves once a page with that title exists.
        let missing = page("m", "Missing", 4);
        pages.push(missing.clone());
        assert_eq!(Corpus::new(&pages, &content).relations(&missing).incoming.len(), 1);

        // A whiteboard on Gamma connecting Alpha -> Beta and Alpha -> a text note.
        let node = |id: &str, page: Option<&PageMeta>, text: &str| BoardNode {
            id: id.into(),
            kind: if page.is_some() { NodeKind::Page } else { NodeKind::Text },
            page_id: page.map(|p| p.id.clone()),
            text: text.into(),
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            color: None,
            scale: 1.0,
        };
        let board = Board {
            nodes: vec![node("n1", Some(&a), ""), node("n2", Some(&b), ""), node("n3", None, "open question")],
            edges: vec![
                BoardEdge { id: "e1".into(), from: "n1".into(), to: "n2".into(), label: "blocks".into(), ..Default::default() },
                BoardEdge { id: "e2".into(), from: "n1".into(), to: "n3".into(), label: String::new(), ..Default::default() },
            ],
            strokes: Vec::new(),
        };
        content.insert("c".to_owned(), PageContent::new(String::new(), board));
        let corpus = Corpus::new(&pages, &content);

        let rel = corpus.relations(&a);
        let edge = rel.outgoing.iter().find(|r| r.kind == LinkKind::BoardEdge && r.page.is_some()).unwrap();
        assert_eq!(edge.page.as_ref().unwrap().title, "Beta");
        assert_eq!(edge.label.as_deref(), Some("blocks"));
        assert_eq!(edge.board.as_ref().unwrap().title, "Gamma");
        assert!(rel.outgoing.iter().any(|r| r.target_title.as_deref() == Some("open question")));
        assert!(rel.incoming.iter().any(|r| r.kind == LinkKind::BoardCard && r.page.as_ref().unwrap().title == "Gamma"));
        let rel_b = corpus.relations(&b);
        assert!(rel_b.incoming.iter().any(|r| r.kind == LinkKind::BoardEdge && r.label.as_deref() == Some("blocks")));
        let rel_c = corpus.relations(&c);
        assert_eq!(rel_c.outgoing.iter().filter(|r| r.kind == LinkKind::BoardCard).count(), 2);

        let graph = corpus.graph();
        assert_eq!(graph.pages.len(), 4);
        let kinds = |k: &str| graph.edges.iter().filter(|e| e.kind == k).count();
        assert_eq!((kinds("wikilink"), kinds("board_edge"), kinds("board_card")), (3, 1, 2));
    }

    #[test]
    fn the_oldest_page_owns_a_title() {
        let pages = vec![page("new", "Notes", 5), page("old", "notes", 1)];
        let content = HashMap::from([("x".to_owned(), PageContent::new("[[Notes]]".into(), Board::default()))]);
        let mut all = pages.clone();
        all.push(page("x", "Linker", 9));
        let corpus = Corpus::new(&all, &content);
        assert_eq!(corpus.relations(&all[2]).outgoing[0].page.as_ref().unwrap().id, "old");
        assert!(corpus.relations(&pages[0]).incoming.is_empty());
    }

    #[test]
    fn search_folds_case_in_any_script() {
        let mut a = page("a", "Roadmap", 1);
        let b = page("b", "Заметки", 2);
        a.updated_at = 1;
        let pages = vec![a, b];
        let content = HashMap::from([
            ("a".to_owned(), PageContent::new("Ship the Whiteboard in Q3".into(), Board::default())),
            ("b".to_owned(), PageContent::new("Про ДОСКУ и связи".into(), Board::default())),
        ]);
        let corpus = Corpus::new(&pages, &content);
        assert_eq!(corpus.search("whiteboard", 10)[0].page.id, "a");
        let hits = corpus.search("доску", 10);
        assert_eq!(hits[0].page.id, "b");
        assert!(hits[0].snippet.contains("ДОСКУ"));
        assert_eq!(corpus.search("ЗАМЕТ", 10).len(), 1);
        assert!(corpus.search("  ", 10).is_empty());
        assert_eq!(snippet(&"x".repeat(300), "zz").chars().count(), 161);
    }
}
