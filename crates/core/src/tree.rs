//! Helpers for the page tree: sibling ordering and flat-list traversal.

use std::collections::{HashMap, HashSet};

use crate::model::{Id, PageMeta};

/// Gap left between sibling positions when they are assigned or renumbered.
pub const POSITION_STEP: f64 = 1024.0;

/// Positions closer than this need the siblings renumbered before inserting.
pub const MIN_GAP: f64 = 1e-6;

/// A position between two neighbours. `None` means "no neighbour on that side".
pub fn position_between(before: Option<f64>, after: Option<f64>) -> f64 {
    match (before, after) {
        (None, None) => POSITION_STEP,
        (Some(b), None) => b + POSITION_STEP,
        (None, Some(a)) => a - POSITION_STEP,
        (Some(b), Some(a)) => (b + a) / 2.0,
    }
}

/// A page with its depth, as produced by [`flatten`].
#[derive(Clone, Debug, PartialEq)]
pub struct TreeRow<'a> {
    pub page: &'a PageMeta,
    pub depth: usize,
    pub has_children: bool,
}

/// Children of each parent, sorted by position. Pages whose parent is missing
/// from `pages` are treated as top-level so they never disappear.
pub fn children_map(pages: &[PageMeta]) -> HashMap<Option<&str>, Vec<&PageMeta>> {
    let known: HashSet<&str> = pages.iter().map(|p| p.id.as_str()).collect();
    let mut map: HashMap<Option<&str>, Vec<&PageMeta>> = HashMap::new();
    for page in pages {
        let parent = page.parent_id.as_deref().filter(|id| known.contains(id));
        map.entry(parent).or_default().push(page);
    }
    for siblings in map.values_mut() {
        siblings.sort_by(|a, b| {
            a.position
                .partial_cmp(&b.position)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
    }
    map
}

/// Depth-first listing of the tree. Children of a page are included only when
/// `is_expanded` returns true for it.
pub fn flatten<'a>(
    pages: &'a [PageMeta],
    is_expanded: impl Fn(&str) -> bool,
) -> Vec<TreeRow<'a>> {
    let map = children_map(pages);
    let mut rows = Vec::with_capacity(pages.len());
    let mut stack: Vec<(&PageMeta, usize)> = map
        .get(&None)
        .map(|roots| roots.iter().rev().map(|p| (*p, 0)).collect())
        .unwrap_or_default();
    while let Some((page, depth)) = stack.pop() {
        let children = map.get(&Some(page.id.as_str()));
        rows.push(TreeRow {
            page,
            depth,
            has_children: children.is_some_and(|c| !c.is_empty()),
        });
        if let Some(children) = children
            && is_expanded(&page.id)
        {
            stack.extend(children.iter().rev().map(|p| (*p, depth + 1)));
        }
    }
    rows
}

/// Ids of `root` and everything below it.
pub fn subtree_ids(pages: &[PageMeta], root: &str) -> Vec<Id> {
    let map = children_map(pages);
    let mut out = vec![root.to_owned()];
    let mut i = 0;
    while i < out.len() {
        if let Some(children) = map.get(&Some(out[i].as_str())) {
            let ids: Vec<Id> = children.iter().map(|p| p.id.clone()).collect();
            out.extend(ids);
        }
        i += 1;
    }
    out
}

/// The chain of ancestors of `id`, root first, not including `id` itself.
pub fn ancestors<'a>(pages: &'a [PageMeta], id: &str) -> Vec<&'a PageMeta> {
    let by_id: HashMap<&str, &PageMeta> = pages.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut chain = Vec::new();
    let mut current = by_id.get(id).and_then(|p| p.parent_id.as_deref());
    while let Some(parent_id) = current {
        let Some(parent) = by_id.get(parent_id) else { break };
        if chain.len() > pages.len() {
            break; // a cycle; the server never stores one, but do not loop forever
        }
        chain.push(*parent);
        current = parent.parent_id.as_deref();
    }
    chain.reverse();
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(id: &str, parent: Option<&str>, position: f64) -> PageMeta {
        PageMeta {
            whiteboard: false,
            id: id.into(),
            org_id: "o".into(),
            parent_id: parent.map(Into::into),
            position,
            title: id.to_uppercase(),
            icon: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn flattens_in_position_order() {
        let pages = vec![
            page("b", None, 2.0),
            page("a", None, 1.0),
            page("a2", Some("a"), 2.0),
            page("a1", Some("a"), 1.0),
            page("a1x", Some("a1"), 1.0),
            page("orphan", Some("gone"), 0.5),
        ];
        let all: Vec<_> = flatten(&pages, |_| true)
            .iter()
            .map(|r| (r.page.id.clone(), r.depth))
            .collect();
        assert_eq!(
            all,
            [("orphan", 0), ("a", 0), ("a1", 1), ("a1x", 2), ("a2", 1), ("b", 0)]
                .map(|(id, d)| (id.to_owned(), d))
        );
        let collapsed: Vec<_> = flatten(&pages, |id| id == "a")
            .iter()
            .map(|r| r.page.id.clone())
            .collect();
        assert_eq!(collapsed, ["orphan", "a", "a1", "a2", "b"]);
        assert!(flatten(&pages, |_| false)[1].has_children);
    }

    #[test]
    fn subtree_and_ancestors() {
        let pages = vec![
            page("a", None, 1.0),
            page("a1", Some("a"), 1.0),
            page("a1x", Some("a1"), 1.0),
            page("b", None, 2.0),
        ];
        assert_eq!(subtree_ids(&pages, "a"), ["a", "a1", "a1x"]);
        let chain: Vec<_> = ancestors(&pages, "a1x").iter().map(|p| p.id.as_str()).collect();
        assert_eq!(chain, ["a", "a1"]);
        assert!(ancestors(&pages, "b").is_empty());
    }

    #[test]
    fn positions() {
        assert_eq!(position_between(None, None), POSITION_STEP);
        assert_eq!(position_between(Some(10.0), None), 10.0 + POSITION_STEP);
        assert_eq!(position_between(None, Some(10.0)), 10.0 - POSITION_STEP);
        assert_eq!(position_between(Some(1.0), Some(2.0)), 1.5);
    }
}
