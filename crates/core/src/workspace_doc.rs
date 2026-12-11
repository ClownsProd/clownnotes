//! The workspace document: a CRDT holding a whole workspace's page tree, for
//! using the app without a server (a local workspace, later synced through
//! files). On a server the same facts live in SQLite; here two replicas that
//! changed the tree independently merge by exchanging updates.
//!
//! Layout inside the Loro document:
//!
//! - `pages` — a movable tree (`LoroTree`) with fractional indexes for the
//!   order of siblings. Each node's metadata map holds `title`, `icon`,
//!   `whiteboard`, `created_at`, `updated_at` and, while the page is in the
//!   trash, `deleted_at`. Loro refuses moves that would make a cycle, also
//!   when two replicas' concurrent moves would.
//! - `workspace` — a map with the workspace's `id` and `name`.
//! - `blobs` — a map of file id (a content hash) → JSON of its [`BlobInfo`].
//! - `deleted_blobs` — file id → when it was deleted, so every replica
//!   removes its copy (and only files deleted on purpose are removed).
//!
//! A page's id is its tree node id written as `<peer>n<counter>` in hex, so
//! it is unique across replicas and maps back to the node without an index.
//! Trashing marks a page and its live sub-pages with the same `deleted_at`;
//! the nodes stay in the tree so restoring puts them back where they were.

use std::collections::HashSet;

use loro::{ExportMode, LoroDoc, LoroMap, LoroTree, LoroValue, TreeID, TreeParentId, ValueOrContainer};

use crate::doc::{DocError, VersionVector};
use crate::model::{BlobInfo, Id, PageMeta, TrashedPage};

const PAGES: &str = "pages";
const WORKSPACE: &str = "workspace";
const BLOBS: &str = "blobs";
const DELETED_BLOBS: &str = "deleted_blobs";

fn err(e: impl std::fmt::Display) -> DocError {
    DocError(e.to_string())
}

/// A page's id for a tree node.
pub fn page_id(node: TreeID) -> Id {
    format!("{:x}n{:x}", node.peer, node.counter)
}

/// The tree node a page id names, if it is one.
fn node_of(id: &str) -> Option<TreeID> {
    let (peer, counter) = id.split_once('n')?;
    Some(TreeID { peer: u64::from_str_radix(peer, 16).ok()?, counter: i32::from_str_radix(counter, 16).ok()? })
}

pub struct WorkspaceDoc {
    doc: LoroDoc,
}

impl WorkspaceDoc {
    /// A new workspace with this id and name.
    pub fn new(id: &str, name: &str) -> Result<Self, DocError> {
        let this = Self { doc: LoroDoc::new() };
        this.tree().enable_fractional_index(0);
        let meta = this.doc.get_map(WORKSPACE);
        meta.insert("id", id).map_err(err)?;
        meta.insert("name", name).map_err(err)?;
        this.doc.commit();
        Ok(this)
    }

    /// Loads a workspace from a snapshot or concatenated updates.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DocError> {
        let this = Self { doc: LoroDoc::new() };
        this.doc.import(bytes).map_err(err)?;
        this.tree().enable_fractional_index(0);
        Ok(this)
    }

    /// Merges a snapshot or update from any replica.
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

    /// Everything this replica has that one at `since` lacks.
    pub fn updates_since(&self, since: &VersionVector) -> Vec<u8> {
        self.doc.commit();
        if &self.doc.oplog_vv() == since {
            return Vec::new();
        }
        self.doc.export(ExportMode::updates(since)).unwrap_or_default()
    }

    fn tree(&self) -> LoroTree {
        self.doc.get_tree(PAGES)
    }

    pub fn id(&self) -> Id {
        string(&self.doc.get_map(WORKSPACE), "id").unwrap_or_default()
    }

    pub fn name(&self) -> String {
        string(&self.doc.get_map(WORKSPACE), "name").unwrap_or_default()
    }

    // ---- Reading ----

    /// The node of a page that exists, trashed or not.
    fn node(&self, id: &str) -> Result<TreeID, DocError> {
        node_of(id)
            .filter(|node| self.tree().contains(*node) && !self.tree().is_node_deleted(node).unwrap_or(true))
            .ok_or_else(|| DocError(format!("no page {id}")))
    }

    /// Whether a page with this id exists here, in the trash or not.
    pub fn contains(&self, id: &str) -> bool {
        self.node(id).is_ok()
    }

    fn meta(&self, node: TreeID) -> Result<LoroMap, DocError> {
        self.tree().get_meta(node).map_err(err)
    }

    fn parent_node(&self, node: TreeID) -> Option<TreeID> {
        match self.tree().parent(node) {
            Some(TreeParentId::Node(parent)) => Some(parent),
            _ => None,
        }
    }

    fn deleted_at(&self, node: TreeID) -> Option<i64> {
        self.meta(node).ok().and_then(|meta| int(&meta, "deleted_at"))
    }

    fn page_meta(&self, node: TreeID, position: usize) -> Result<PageMeta, DocError> {
        let meta = self.meta(node)?;
        Ok(PageMeta {
            id: page_id(node),
            org_id: self.id(),
            parent_id: self.parent_node(node).map(page_id),
            position: position as f64,
            title: string(&meta, "title").unwrap_or_else(|| "Untitled".into()),
            icon: string(&meta, "icon").filter(|icon| !icon.is_empty()),
            whiteboard: bool_value(&meta, "whiteboard"),
            created_at: int(&meta, "created_at").unwrap_or(0),
            updated_at: int(&meta, "updated_at").unwrap_or(0),
        })
    }

    /// Every page not in the trash, parents before children and siblings in
    /// their order (`position` is the index among siblings).
    pub fn pages(&self) -> Vec<PageMeta> {
        let mut out = Vec::new();
        self.walk(TreeParentId::Root, &mut out);
        out
    }

    fn walk(&self, parent: TreeParentId, out: &mut Vec<PageMeta>) {
        for (position, node) in self.tree().children(parent).unwrap_or_default().into_iter().enumerate() {
            if self.deleted_at(node).is_some() {
                continue;
            }
            if let Ok(page) = self.page_meta(node, position) {
                out.push(page);
                self.walk(TreeParentId::Node(node), out);
            }
        }
    }

    /// A page not in the trash.
    pub fn page(&self, id: &str) -> Result<PageMeta, DocError> {
        let node = self.node(id)?;
        if self.deleted_at(node).is_some() {
            return Err(DocError(format!("page {id} is in the trash")));
        }
        let siblings = self.tree().children(self.tree().parent(node).unwrap_or(TreeParentId::Root)).unwrap_or_default();
        let position = siblings.iter().position(|n| *n == node).unwrap_or(0);
        self.page_meta(node, position)
    }

    /// Pages in the trash whose parent was not trashed with them: what can be
    /// restored. Most recently trashed first.
    pub fn trash(&self) -> Vec<TrashedPage> {
        let mut out = Vec::new();
        for node in self.tree().nodes() {
            if self.tree().is_node_deleted(&node).unwrap_or(true) {
                continue;
            }
            let Some(stamp) = self.deleted_at(node) else { continue };
            let with_parent = self.parent_node(node).is_some_and(|parent| self.deleted_at(parent) == Some(stamp));
            if !with_parent {
                let title = self.meta(node).ok().and_then(|meta| string(&meta, "title")).unwrap_or_default();
                out.push(TrashedPage { id: page_id(node), title, deleted_at: stamp });
            }
        }
        out.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at).then_with(|| a.id.cmp(&b.id)));
        out
    }

    // ---- Changing ----

    /// A new page, after the last child of `parent` (or at the top level).
    pub fn create(&self, parent: Option<&str>, title: &str, now: i64) -> Result<PageMeta, DocError> {
        let parent = match parent {
            Some(id) => TreeParentId::Node(self.live_node(id)?),
            None => TreeParentId::Root,
        };
        let count = self.tree().children_num(parent).unwrap_or(0);
        let node = self.tree().create_at(parent, count).map_err(err)?;
        let meta = self.meta(node)?;
        meta.insert("title", clean_title(title)).map_err(err)?;
        meta.insert("created_at", now).map_err(err)?;
        meta.insert("updated_at", now).map_err(err)?;
        self.doc.commit();
        self.page(&page_id(node))
    }

    fn live_node(&self, id: &str) -> Result<TreeID, DocError> {
        let node = self.node(id)?;
        if self.deleted_at(node).is_some() {
            return Err(DocError(format!("page {id} is in the trash")));
        }
        Ok(node)
    }

    pub fn set_title(&self, id: &str, title: &str, now: i64) -> Result<(), DocError> {
        let meta = self.meta(self.live_node(id)?)?;
        meta.insert("title", clean_title(title)).map_err(err)?;
        meta.insert("updated_at", now).map_err(err)?;
        self.doc.commit();
        Ok(())
    }

    /// Sets or (with an empty string) clears a page's icon.
    pub fn set_icon(&self, id: &str, icon: &str) -> Result<(), DocError> {
        self.meta(self.live_node(id)?)?.insert("icon", icon.trim()).map_err(err)?;
        self.doc.commit();
        Ok(())
    }

    pub fn set_whiteboard(&self, id: &str, whiteboard: bool) -> Result<(), DocError> {
        self.meta(self.live_node(id)?)?.insert("whiteboard", whiteboard).map_err(err)?;
        self.doc.commit();
        Ok(())
    }

    /// Notes that a page's content changed at `now`. Only moves the time
    /// forward by at least a minute, so typing does not grow the workspace
    /// document with every keystroke.
    pub fn touch(&self, id: &str, now: i64) -> Result<(), DocError> {
        let meta = self.meta(self.live_node(id)?)?;
        if int(&meta, "updated_at").is_none_or(|at| now - at >= 60_000) {
            meta.insert("updated_at", now).map_err(err)?;
            self.doc.commit();
        }
        Ok(())
    }

    /// Moves a page under `parent` (`None`: the top level), right after the
    /// sibling `after`, else first, or last when `append` is set.
    pub fn move_page(&self, id: &str, parent: Option<&str>, after: Option<&str>, append: bool) -> Result<(), DocError> {
        let node = self.live_node(id)?;
        let parent_node = match parent {
            Some(parent) => {
                let parent = self.live_node(parent)?;
                // Loro refuses a cycle too; this gives the clearer message.
                let mut cursor = Some(parent);
                while let Some(ancestor) = cursor {
                    if ancestor == node {
                        return Err(DocError("a page cannot be moved inside itself or its own sub-pages".into()));
                    }
                    cursor = self.parent_node(ancestor);
                }
                TreeParentId::Node(parent)
            }
            None => TreeParentId::Root,
        };
        match after {
            Some(after) => {
                let after = self.node(after)?;
                if self.tree().parent(after) != Some(parent_node) {
                    return Err(DocError("the page to insert after is not a child of that parent".into()));
                }
                if after != node {
                    self.tree().mov_after(node, after).map_err(err)?;
                }
            }
            None => {
                let others = self.tree().children(parent_node).unwrap_or_default().into_iter().filter(|n| *n != node).count();
                self.tree().mov_to(node, parent_node, if append { others } else { 0 }).map_err(err)?;
            }
        }
        self.doc.commit();
        Ok(())
    }

    /// Moves a page and its live sub-pages to the trash.
    pub fn trash_page(&self, id: &str, now: i64) -> Result<(), DocError> {
        let node = self.live_node(id)?;
        self.mark(node, now)?;
        self.doc.commit();
        Ok(())
    }

    fn mark(&self, node: TreeID, stamp: i64) -> Result<(), DocError> {
        if self.deleted_at(node).is_some() {
            return Ok(());
        }
        self.meta(node)?.insert("deleted_at", stamp).map_err(err)?;
        for child in self.tree().children(TreeParentId::Node(node)).unwrap_or_default() {
            self.mark(child, stamp)?;
        }
        Ok(())
    }

    /// Brings a trashed page back with the sub-pages trashed with it. When
    /// its parent is still in the trash it returns at the top level.
    pub fn restore(&self, id: &str) -> Result<(), DocError> {
        let node = self.node(id)?;
        let stamp = self.deleted_at(node).ok_or_else(|| DocError(format!("page {id} is not in the trash")))?;
        if self.parent_node(node).is_some_and(|parent| self.deleted_at(parent).is_some()) {
            let count = self.tree().children_num(TreeParentId::Root).unwrap_or(0);
            self.tree().mov_to(node, TreeParentId::Root, count).map_err(err)?;
        }
        self.unmark(node, stamp)?;
        self.doc.commit();
        Ok(())
    }

    /// Deletes a trashed page for good, with the sub-pages trashed with it.
    /// Returns the pages deleted.
    pub fn purge(&self, id: &str) -> Result<Vec<Id>, DocError> {
        let node = self.node(id)?;
        let stamp = self.deleted_at(node).ok_or_else(|| DocError(format!("page {id} is not in the trash")))?;
        let mut group = HashSet::new();
        self.collect_trashed_with(node, stamp, &mut group);
        self.delete_for_good(group)
    }

    fn collect_trashed_with(&self, node: TreeID, stamp: i64, into: &mut HashSet<TreeID>) {
        if self.deleted_at(node) != Some(stamp) {
            return;
        }
        into.insert(node);
        for child in self.tree().children(TreeParentId::Node(node)).unwrap_or_default() {
            self.collect_trashed_with(child, stamp, into);
        }
    }

    /// Deletes for good every page in the trash, or with `before` those
    /// trashed before that moment. Returns the pages deleted.
    pub fn purge_trash(&self, before: Option<i64>) -> Result<Vec<Id>, DocError> {
        let group: HashSet<TreeID> = self
            .tree()
            .nodes()
            .into_iter()
            .filter(|node| !self.tree().is_node_deleted(node).unwrap_or(true))
            .filter(|node| self.deleted_at(*node).is_some_and(|at| before.is_none_or(|before| at < before)))
            .collect();
        self.delete_for_good(group)
    }

    /// Deletes the pages; trashed pages under them that are not deleted
    /// with them (trashed earlier on their own) stay in the trash, at the
    /// top level.
    fn delete_for_good(&self, group: HashSet<TreeID>) -> Result<Vec<Id>, DocError> {
        if group.is_empty() {
            return Ok(Vec::new());
        }
        for node in &group {
            for child in self.tree().children(TreeParentId::Node(*node)).unwrap_or_default() {
                if !group.contains(&child) {
                    let count = self.tree().children_num(TreeParentId::Root).unwrap_or(0);
                    self.tree().mov_to(child, TreeParentId::Root, count).map_err(err)?;
                }
            }
        }
        for node in &group {
            if !self.parent_node(*node).is_some_and(|parent| group.contains(&parent)) {
                self.tree().delete(*node).map_err(err)?;
            }
        }
        self.doc.commit();
        let mut ids: Vec<Id> = group.into_iter().map(page_id).collect();
        ids.sort();
        Ok(ids)
    }

    /// Pages deleted for good, here or on another device.
    pub fn purged_pages(&self) -> Vec<Id> {
        self.tree()
            .nodes()
            .into_iter()
            .filter(|node| self.tree().is_node_deleted(node).unwrap_or(false))
            .map(page_id)
            .collect()
    }

    /// Whether the page was deleted for good.
    pub fn is_purged(&self, id: &str) -> bool {
        node_of(id).is_some_and(|node| self.tree().contains(node) && self.tree().is_node_deleted(&node).unwrap_or(false))
    }

    fn unmark(&self, node: TreeID, stamp: i64) -> Result<(), DocError> {
        if self.deleted_at(node) != Some(stamp) {
            return Ok(());
        }
        self.meta(node)?.delete("deleted_at").map_err(err)?;
        for child in self.tree().children(TreeParentId::Node(node)).unwrap_or_default() {
            self.unmark(child, stamp)?;
        }
        Ok(())
    }

    // ---- Files ----

    /// Adds a file; adding one deleted before (the same content) brings it back.
    pub fn add_blob(&self, info: &BlobInfo) -> Result<(), DocError> {
        let json = serde_json::to_string(info).map_err(err)?;
        self.doc.get_map(BLOBS).insert(&info.id, json).map_err(err)?;
        let deleted = self.doc.get_map(DELETED_BLOBS);
        if deleted.get(&info.id).is_some() {
            deleted.delete(&info.id).map_err(err)?;
        }
        self.doc.commit();
        Ok(())
    }

    /// Deletes a file: it leaves the list and is marked deleted.
    pub fn delete_blob(&self, id: &str, now: i64) -> Result<(), DocError> {
        let blobs = self.doc.get_map(BLOBS);
        if blobs.get(id).is_none() {
            return Err(DocError(format!("no file {id}")));
        }
        blobs.delete(id).map_err(err)?;
        self.doc.get_map(DELETED_BLOBS).insert(id, now).map_err(err)?;
        self.doc.commit();
        Ok(())
    }

    /// Files deleted on purpose (and not added again since).
    pub fn deleted_blobs(&self) -> Vec<Id> {
        let blobs = self.doc.get_map(BLOBS);
        let mut out: Vec<Id> = self
            .doc
            .get_map(DELETED_BLOBS)
            .keys()
            .map(|id| id.to_string())
            .filter(|id| blobs.get(id).is_none())
            .collect();
        out.sort();
        out
    }

    /// Every page, in the trash or not: id, title and whether it is trashed.
    pub fn all_pages(&self) -> Vec<(Id, String, bool)> {
        let mut out: Vec<(Id, String, bool)> = self
            .tree()
            .nodes()
            .into_iter()
            .filter(|node| !self.tree().is_node_deleted(node).unwrap_or(true))
            .map(|node| {
                let title = self.meta(node).ok().and_then(|meta| string(&meta, "title")).unwrap_or_default();
                (page_id(node), title, self.deleted_at(node).is_some())
            })
            .collect();
        out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    pub fn blob(&self, id: &str) -> Option<BlobInfo> {
        string(&self.doc.get_map(BLOBS), id).and_then(|json| serde_json::from_str(&json).ok())
    }

    /// Every file added to the workspace.
    pub fn blobs(&self) -> Vec<BlobInfo> {
        let map = self.doc.get_map(BLOBS);
        let mut out: Vec<BlobInfo> = map.keys().filter_map(|id| self.blob(id.as_ref())).collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }
}

fn clean_title(title: &str) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() { "Untitled".to_owned() } else { title }
}

fn value(map: &LoroMap, key: &str) -> Option<LoroValue> {
    match map.get(key)? {
        ValueOrContainer::Value(value) => Some(value),
        _ => None,
    }
}

fn string(map: &LoroMap, key: &str) -> Option<String> {
    match value(map, key)? {
        LoroValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

fn int(map: &LoroMap, key: &str) -> Option<i64> {
    match value(map, key)? {
        LoroValue::I64(n) => Some(n),
        LoroValue::Double(n) => Some(n as i64),
        _ => None,
    }
}

fn bool_value(map: &LoroMap, key: &str) -> bool {
    matches!(value(map, key), Some(LoroValue::Bool(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(doc: &WorkspaceDoc) -> Vec<String> {
        doc.pages()
            .iter()
            .map(|p| match &p.parent_id {
                Some(parent) => format!("{} < {}", p.title, doc.page(parent).unwrap().title),
                None => p.title.clone(),
            })
            .collect()
    }

    #[test]
    fn pages_are_created_moved_and_renamed() {
        let doc = WorkspaceDoc::new("ws1", "Mine").unwrap();
        assert_eq!((doc.id().as_str(), doc.name().as_str()), ("ws1", "Mine"));
        let a = doc.create(None, "A", 1).unwrap();
        let b = doc.create(None, "  B  page ", 2).unwrap();
        let c = doc.create(Some(&a.id), "", 3).unwrap();
        assert_eq!(c.parent_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(titles(&doc), ["A", "Untitled < A", "B page"]);
        assert_eq!(doc.page(&b.id).unwrap().position, 1.0);

        doc.move_page(&b.id, None, None, false).unwrap();
        assert_eq!(titles(&doc), ["B page", "A", "Untitled < A"]);
        doc.move_page(&b.id, Some(&a.id), Some(&c.id), false).unwrap();
        assert_eq!(titles(&doc), ["A", "Untitled < A", "B page < A"]);
        assert!(doc.move_page(&a.id, Some(&b.id), None, true).is_err(), "no cycles");
        assert!(doc.move_page(&c.id, None, Some(&b.id), false).is_err(), "after must be a sibling");

        doc.set_title(&c.id, "C", 9).unwrap();
        doc.set_icon(&c.id, "🎈").unwrap();
        doc.set_whiteboard(&c.id, true).unwrap();
        let c = doc.page(&c.id).unwrap();
        assert_eq!((c.title.as_str(), c.icon.as_deref(), c.whiteboard, c.updated_at), ("C", Some("🎈"), true, 9));
        doc.set_icon(&c.id, "").unwrap();
        assert_eq!(doc.page(&c.id).unwrap().icon, None);

        // The ids survive a snapshot.
        let copy = WorkspaceDoc::from_bytes(&doc.snapshot()).unwrap();
        assert_eq!(copy.pages(), doc.pages());
    }

    #[test]
    fn trash_and_restore_keep_the_subtree() {
        let doc = WorkspaceDoc::new("ws1", "Mine").unwrap();
        let a = doc.create(None, "A", 1).unwrap();
        let b = doc.create(Some(&a.id), "B", 1).unwrap();
        let c = doc.create(Some(&b.id), "C", 1).unwrap();
        doc.trash_page(&c.id, 10).unwrap();
        doc.trash_page(&a.id, 20).unwrap();
        assert!(doc.pages().is_empty());
        let trash: Vec<_> = doc.trash().into_iter().map(|t| t.title).collect();
        assert_eq!(trash, ["A", "C"]);
        assert!(doc.create(Some(&b.id), "D", 1).is_err());

        doc.restore(&c.id).unwrap();
        assert_eq!(titles(&doc), ["C"], "its parent is still trashed: top level");
        doc.restore(&a.id).unwrap();
        assert_eq!(titles(&doc), ["A", "B < A", "C"]);
    }

    #[test]
    fn a_page_deleted_for_good_leaves_what_was_trashed_before_it() {
        let doc = WorkspaceDoc::new("ws1", "Mine").unwrap();
        let a = doc.create(None, "A", 1).unwrap();
        let b = doc.create(Some(&a.id), "B", 1).unwrap();
        let c = doc.create(Some(&b.id), "C", 1).unwrap();
        let old = doc.create(None, "Old", 1).unwrap();
        doc.trash_page(&c.id, 10).unwrap();
        doc.trash_page(&a.id, 20).unwrap();
        doc.trash_page(&old.id, 5).unwrap();

        let mut gone = doc.purge(&a.id).unwrap();
        gone.sort();
        let mut expected = vec![a.id.clone(), b.id.clone()];
        expected.sort();
        assert_eq!(gone, expected);
        let trash: Vec<_> = doc.trash().into_iter().map(|t| t.title).collect();
        assert_eq!(trash, ["C", "Old"], "C was trashed on its own before");
        assert!(doc.is_purged(&a.id) && doc.is_purged(&b.id) && !doc.is_purged(&c.id));
        doc.restore(&c.id).unwrap();
        assert_eq!(titles(&doc), ["C"]);

        // Only what is older than the moment given; then all of it.
        let e = doc.create(None, "E", 1).unwrap();
        doc.trash_page(&e.id, 50).unwrap();
        assert_eq!(doc.purge_trash(Some(30)).unwrap(), [old.id.as_str()]);
        assert_eq!(doc.purge_trash(None).unwrap(), [e.id.as_str()]);
        assert!(doc.trash().is_empty());
        assert!(doc.all_pages().iter().all(|(id, _, _)| id == &c.id));

        // Another device learns it.
        let copy = WorkspaceDoc::from_bytes(&doc.snapshot()).unwrap();
        assert!(copy.is_purged(&e.id));
        assert_eq!(copy.purged_pages().len(), 4);
    }

    #[test]
    fn concurrent_changes_merge() {
        let one = WorkspaceDoc::new("ws1", "Mine").unwrap();
        let a = one.create(None, "A", 1).unwrap();
        let b = one.create(None, "B", 1).unwrap();
        let two = WorkspaceDoc::from_bytes(&one.snapshot()).unwrap();
        let (v1, v2) = (one.version(), two.version());

        // One moves B under A while the other renames it; and each moves one
        // page under the other, which would make a cycle.
        one.move_page(&b.id, Some(&a.id), None, true).unwrap();
        two.set_title(&b.id, "B renamed", 5).unwrap();
        let c = one.create(None, "C", 1).unwrap();
        let d = two.create(None, "D", 1).unwrap();
        two.import(&one.updates_since(&v1)).unwrap();
        one.import(&two.updates_since(&v2)).unwrap();
        let (v1, v2) = (one.version(), two.version());
        one.move_page(&c.id, Some(&d.id), None, true).unwrap();
        two.move_page(&d.id, Some(&c.id), None, true).unwrap();
        two.import(&one.updates_since(&v1)).unwrap();
        one.import(&two.updates_since(&v2)).unwrap();

        assert_eq!(one.pages(), two.pages());
        let b = one.page(&b.id).unwrap();
        assert_eq!((b.title.as_str(), b.parent_id.as_deref()), ("B renamed", Some(a.id.as_str())));
        // Exactly one of the crossing moves won; both pages are still there.
        let c = one.page(&c.id).unwrap();
        let d = one.page(&d.id).unwrap();
        assert!(c.parent_id.is_some() != d.parent_id.is_some(), "{c:?} {d:?}");
    }

    #[test]
    fn files_are_listed_by_id() {
        let doc = WorkspaceDoc::new("ws1", "Mine").unwrap();
        let info = BlobInfo {
            id: "abc".into(),
            org_id: "ws1".into(),
            name: "a.png".into(),
            mime: "image/png".into(),
            size: 3,
            created_at: 1,
            created_by: None,
            used_in: Vec::new(),
            in_trash: Vec::new(),
        };
        doc.add_blob(&info).unwrap();
        assert_eq!(doc.blob("abc"), Some(info.clone()));
        assert_eq!(doc.blob("nope"), None);
        assert_eq!(doc.blobs(), std::slice::from_ref(&info));
        // Deleting marks it for every replica; adding it again unmarks it.
        let other = WorkspaceDoc::from_bytes(&doc.snapshot()).unwrap();
        doc.delete_blob("abc", 5).unwrap();
        assert!(doc.delete_blob("abc", 6).is_err());
        assert!(doc.blobs().is_empty());
        other.import(&doc.snapshot()).unwrap();
        assert_eq!(other.deleted_blobs(), ["abc"]);
        assert!(other.blob("abc").is_none());
        other.add_blob(&info).unwrap();
        assert!(other.deleted_blobs().is_empty());
        doc.import(&other.snapshot()).unwrap();
        assert_eq!(doc.blobs(), [info]);
    }
}
