//! Live page documents.
//!
//! The hub keeps the CRDT document of every page that is open somewhere,
//! merges updates into it, persists them, re-derives the search text and the
//! relation indexes, and fans updates out to the other subscribers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use clown_core::doc::DocError;
use clown_core::links::parse_links;
use clown_core::proto::{CursorAt, ServerMsg};
use clown_core::{Id, PageDoc, PageMeta, Viewer};
use tokio::sync::broadcast;

use crate::error::AppResult;
use crate::store::{Store, now_ms};

/// Stored updates are folded into a snapshot once this many have accumulated.
const COMPACT_AFTER: usize = 200;

/// A page keeps a version of itself for rolling back when it is edited
/// after this long without a version being saved.
const VERSION_EVERY_MS: i64 = 10 * 60 * 1000;

/// Origin id used for changes made by the server itself (REST and MCP edits).
pub const SERVER_ORIGIN: u64 = 0;

#[derive(Clone)]
pub struct DocUpdate {
    /// The connection that produced the update; it is not echoed back there.
    pub origin: u64,
    pub data: Arc<Vec<u8>>,
}

/// A notice for every client watching an organization.
#[derive(Clone)]
pub struct OrgEvent {
    pub org_id: Id,
    pub msg: ServerMsg,
}

pub struct Live {
    pub page_id: Id,
    pub org_id: Id,
    doc: Mutex<PageDoc>,
    pub updates: broadcast::Sender<DocUpdate>,
    /// Updates stored since the last snapshot.
    pending: AtomicUsize,
    /// When a version of the page was last saved for its history.
    last_version: AtomicI64,
    /// When the page last changed.
    last_change: AtomicI64,
    /// Who changed the page since its last saved version.
    editors: Mutex<Vec<Id>>,
    /// Where each connection on the page has its cursor; never stored.
    cursors: Mutex<HashMap<u64, (Viewer, CursorAt)>>,
    pub cursor_moves: broadcast::Sender<CursorMove>,
}

/// A connection's cursor moved on a page, or (with `None`) went away.
#[derive(Clone, Debug, PartialEq)]
pub struct CursorMove {
    pub connection: u64,
    pub viewer: Viewer,
    pub at: Option<CursorAt>,
}

impl Live {
    /// Sets where a connection's cursor is and tells everyone on the page.
    pub fn move_cursor(&self, connection: u64, viewer: Viewer, at: Option<CursorAt>) {
        let mut cursors = self.cursors.lock().unwrap_or_else(|p| p.into_inner());
        let before = match &at {
            Some(at) => cursors.insert(connection, (viewer.clone(), at.clone())),
            None => cursors.remove(&connection),
        };
        // Told with the lock held, so moves are told in the order they are kept.
        if before.map(|(_, at)| at) != at {
            let _ = self.cursor_moves.send(CursorMove { connection, viewer, at });
        }
    }

    /// Where everyone's cursors are now, for someone who just arrived.
    pub fn cursors(&self) -> Vec<CursorMove> {
        let cursors = self.cursors.lock().unwrap_or_else(|p| p.into_inner());
        cursors
            .iter()
            .map(|(connection, (viewer, at))| CursorMove {
                connection: *connection,
                viewer: viewer.clone(),
                at: Some(at.clone()),
            })
            .collect()
    }
}

/// Who has a page open, announced whenever that changes.
#[derive(Clone)]
pub struct PresenceEvent {
    pub page_id: Id,
    pub viewers: Vec<Viewer>,
}

pub struct Hub {
    store: Arc<Store>,
    docs: Mutex<HashMap<Id, Arc<Live>>>,
    pub events: broadcast::Sender<OrgEvent>,
    /// Per page, the connections that have it open and whose they are.
    viewers: Mutex<HashMap<Id, Vec<(u64, Viewer)>>>,
    pub presence: broadcast::Sender<PresenceEvent>,
    /// Users whose accounts were deleted or disabled; their connections end.
    pub shut_out: broadcast::Sender<Id>,
}

fn distinct(list: &[(u64, Viewer)]) -> Vec<Viewer> {
    let mut viewers: Vec<Viewer> = Vec::new();
    for (_, viewer) in list {
        if !viewers.iter().any(|v| v.id == viewer.id) {
            viewers.push(viewer.clone());
        }
    }
    viewers
}

impl Hub {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            docs: Mutex::new(HashMap::new()),
            events: broadcast::channel(1024).0,
            viewers: Mutex::new(HashMap::new()),
            presence: broadcast::channel(256).0,
            shut_out: broadcast::channel(64).0,
        }
    }

    /// Records that a connection opened a page and tells everyone on it.
    pub fn join(&self, page_id: &str, connection: u64, viewer: Viewer) {
        self.change_viewers(page_id, |list| {
            list.retain(|(c, _)| *c != connection);
            list.push((connection, viewer));
        });
    }

    /// Records that a connection closed a page and tells everyone on it.
    pub fn leave(&self, page_id: &str, connection: u64) {
        self.change_viewers(page_id, |list| list.retain(|(c, _)| *c != connection));
    }

    /// The people on a page, each once however many windows they have open.
    pub fn viewers(&self, page_id: &str) -> Vec<Viewer> {
        let all = self.viewers.lock().unwrap_or_else(|p| p.into_inner());
        distinct(all.get(page_id).map(Vec::as_slice).unwrap_or_default())
    }

    fn change_viewers(&self, page_id: &str, change: impl FnOnce(&mut Vec<(u64, Viewer)>)) {
        let viewers = {
            let mut all = self.viewers.lock().unwrap_or_else(|p| p.into_inner());
            let list = all.entry(page_id.to_owned()).or_default();
            change(list);
            let viewers = distinct(list);
            if list.is_empty() {
                all.remove(page_id);
            }
            viewers
        };
        let _ = self.presence.send(PresenceEvent { page_id: page_id.to_owned(), viewers });
    }

    pub fn notify(&self, org_id: &str, msg: ServerMsg) {
        // Sending fails only when nobody is connected, which is fine.
        let _ = self.events.send(OrgEvent { org_id: org_id.to_owned(), msg });
    }

    /// Ends the live connections of a user whose account was deleted or
    /// disabled; they were let in before that and would otherwise go on
    /// editing.
    pub fn disconnect(&self, user_id: &str) {
        let _ = self.shut_out.send(user_id.to_owned());
    }

    /// The live document of a page, loaded from storage on first use.
    pub fn open(&self, page: &PageMeta) -> AppResult<Arc<Live>> {
        let mut docs = self.docs.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(live) = docs.get(&page.id) {
            return Ok(live.clone());
        }
        let (snapshot, updates) = self.store.load_doc(&page.id)?;
        let doc = PageDoc::from_bytes(&snapshot)?;
        for update in &updates {
            // A stored update that no longer imports must not make the page
            // unopenable; everything that does import is kept.
            if let Err(e) = doc.import(update) {
                tracing::error!("page {}: skipping a stored update that failed to import: {e}", page.id);
            }
        }
        let live = Arc::new(Live {
            page_id: page.id.clone(),
            org_id: page.org_id.clone(),
            doc: Mutex::new(doc),
            updates: broadcast::channel(256).0,
            pending: AtomicUsize::new(updates.len()),
            last_version: AtomicI64::new(self.store.last_version_at(&page.id)?.unwrap_or(0)),
            last_change: AtomicI64::new(page.updated_at),
            editors: Mutex::new(Vec::new()),
            cursors: Mutex::new(HashMap::new()),
            cursor_moves: broadcast::channel(256).0,
        });
        docs.insert(page.id.clone(), live.clone());
        Ok(live)
    }

    /// Merges an update received from a client of `editor`.
    pub fn apply_remote(&self, live: &Live, data: Vec<u8>, origin: u64, editor: &str) -> AppResult<()> {
        let doc = live.doc.lock().unwrap_or_else(|p| p.into_inner());
        self.keep_version(live, &doc, editor)?;
        doc.import(&data)?;
        self.after_change(live, &doc, data, origin)
    }

    /// Changes a page's document on the server, on behalf of `editor`, and
    /// distributes the result.
    pub fn edit<T>(
        &self,
        page: &PageMeta,
        editor: &str,
        change: impl FnOnce(&PageDoc) -> Result<T, DocError>,
    ) -> AppResult<T> {
        self.edit_as(page, editor, None, change)
    }

    /// [`Hub::edit`], first saving the page's current state as a version
    /// whenever `save_reason` is given.
    pub fn edit_as<T>(
        &self,
        page: &PageMeta,
        editor: &str,
        save_reason: Option<&str>,
        change: impl FnOnce(&PageDoc) -> Result<T, DocError>,
    ) -> AppResult<T> {
        let live = self.open(page)?;
        let doc = live.doc.lock().unwrap_or_else(|p| p.into_inner());
        let before = doc.version();
        let text_before = doc.text();
        let board_before = doc.board();
        let out = change(&doc)?;
        let update = doc.updates_since(&before);
        if !update.is_empty() {
            // The version is of the state before the change, which `change`
            // has already altered; it is saved from the copies taken above.
            self.keep_version_of(&live, &text_before, &board_before, editor, save_reason)?;
            self.after_change(&live, &doc, update, SERVER_ORIGIN)?;
        }
        Ok(out)
    }

    /// Before a change: saves the page as it is now when it has gone long
    /// enough without a saved version, and notes who is about to change it.
    fn keep_version(&self, live: &Live, doc: &PageDoc, editor: &str) -> AppResult<()> {
        if now_ms() - live.last_version.load(Ordering::Relaxed) < VERSION_EVERY_MS {
            self.note_editor(live, editor);
            return Ok(());
        }
        self.keep_version_of(live, &doc.text(), &doc.board(), editor, None)
    }

    fn keep_version_of(
        &self,
        live: &Live,
        text: &str,
        board: &clown_core::Board,
        editor: &str,
        reason: Option<&str>,
    ) -> AppResult<()> {
        let now = now_ms();
        if reason.is_some() || now - live.last_version.load(Ordering::Relaxed) >= VERSION_EVERY_MS {
            let empty = text.trim().is_empty() && board.nodes.is_empty() && board.strokes.is_empty();
            if !empty {
                let editors = std::mem::take(&mut *live.editors.lock().unwrap_or_else(|p| p.into_inner()));
                let at = live.last_change.load(Ordering::Relaxed);
                self.store.save_version(&live.page_id, at, text, board, &editors, reason.unwrap_or("edit"))?;
            }
            live.last_version.store(now, Ordering::Relaxed);
        }
        self.note_editor(live, editor);
        Ok(())
    }

    fn note_editor(&self, live: &Live, editor: &str) {
        let mut editors = live.editors.lock().unwrap_or_else(|p| p.into_inner());
        if !editor.is_empty() && !editors.iter().any(|e| e == editor) {
            editors.push(editor.to_owned());
        }
    }

    /// Reads from a page's document.
    pub fn read<T>(&self, page: &PageMeta, read: impl FnOnce(&PageDoc) -> T) -> AppResult<T> {
        let live = self.open(page)?;
        let doc = live.doc.lock().unwrap_or_else(|p| p.into_inner());
        Ok(read(&doc))
    }

    pub fn snapshot(&self, live: &Live) -> Vec<u8> {
        live.doc.lock().unwrap_or_else(|p| p.into_inner()).snapshot()
    }

    // Runs with the document locked, so storage order matches merge order.
    fn after_change(&self, live: &Live, doc: &PageDoc, update: Vec<u8>, origin: u64) -> AppResult<()> {
        self.store.append_update(&live.page_id, &update)?;
        live.last_change.store(now_ms(), Ordering::Relaxed);
        let markdown = doc.text();
        let relations_changed =
            self.store.set_derived(&live.page_id, &markdown, &parse_links(&markdown), &doc.board())?;
        let _ = live.updates.send(DocUpdate { origin, data: Arc::new(update) });
        if relations_changed {
            self.notify(&live.org_id, ServerMsg::RelationsChanged { page: live.page_id.clone() });
        }
        if live.pending.fetch_add(1, Ordering::Relaxed) + 1 >= COMPACT_AFTER {
            self.store.compact_doc(&live.page_id, &doc.snapshot())?;
            live.pending.store(0, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Drops the documents of pages deleted for good, edits not yet saved
    /// included.
    pub fn forget(&self, page_ids: &[Id]) {
        let mut docs = self.docs.lock().unwrap_or_else(|p| p.into_inner());
        for id in page_ids {
            if let Some(live) = docs.remove(id) {
                live.pending.store(0, Ordering::Relaxed);
            }
        }
    }

    /// Snapshots documents with stored updates and forgets the ones nobody
    /// has open. Called periodically and at shutdown.
    pub fn flush(&self) {
        let lives: Vec<Arc<Live>> =
            self.docs.lock().unwrap_or_else(|p| p.into_inner()).values().cloned().collect();
        for live in &lives {
            if live.pending.load(Ordering::Relaxed) == 0 {
                continue;
            }
            let doc = live.doc.lock().unwrap_or_else(|p| p.into_inner());
            match self.store.compact_doc(&live.page_id, &doc.snapshot()) {
                Ok(()) => live.pending.store(0, Ordering::Relaxed),
                Err(e) => tracing::error!("page {}: snapshot failed: {e:?}", live.page_id),
            }
        }
        drop(lives);
        self.docs.lock().unwrap_or_else(|p| p.into_inner()).retain(|_, live| {
            // The map holds one reference; any other belongs to a connection
            // or a request that is using the document right now.
            Arc::strong_count(live) > 1 || live.pending.load(Ordering::Relaxed) > 0
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clown_core::{BoardEdge, BoardNode, LinkKind, NodeKind};

    #[test]
    fn cursors_are_told_kept_for_newcomers_and_cleared() {
        let store = Arc::new(Store::in_memory().unwrap());
        let user = store.create_user("ann", "", "hash", true).unwrap();
        let org = store.create_org("Acme").unwrap();
        let page = store.create_page(&org.id, None, "Alpha", &user.id).unwrap();
        let live = Hub::new(store).open(&page).unwrap();
        let ann = Viewer { id: user.id.clone(), name: "Ann".into() };
        let at = CursorAt::Board { pointer: Some((1., 2.)), selected: vec!["n1".into()] };

        let mut moves = live.cursor_moves.subscribe();
        live.move_cursor(1, ann.clone(), Some(at.clone()));
        // The same place again is not news.
        live.move_cursor(1, ann.clone(), Some(at.clone()));
        let told = moves.try_recv().unwrap();
        assert_eq!(told, CursorMove { connection: 1, viewer: ann.clone(), at: Some(at) });
        assert!(moves.try_recv().is_err());
        assert_eq!(live.cursors(), [told]);

        live.move_cursor(1, ann.clone(), None);
        live.move_cursor(1, ann, None);
        assert_eq!(moves.try_recv().unwrap().at, None);
        assert!(moves.try_recv().is_err());
        assert!(live.cursors().is_empty());
    }

    #[test]
    fn edits_persist_reindex_and_survive_a_restart() {
        let store = Arc::new(Store::in_memory().unwrap());
        let user = store.create_user("ann", "", "hash", true).unwrap();
        let org = store.create_org("Acme").unwrap();
        let a = store.create_page(&org.id, None, "Alpha", &user.id).unwrap();
        let b = store.create_page(&org.id, None, "Beta", &user.id).unwrap();

        let hub = Hub::new(store.clone());
        let mut events = hub.events.subscribe();
        let live = hub.open(&a).unwrap();
        let mut updates = live.updates.subscribe();

        // A client edits its own replica and sends the update.
        let client = PageDoc::from_bytes(&hub.snapshot(&live)).unwrap();
        let base = client.version();
        client.set_text("Linked to [[Beta]]").unwrap();
        hub.apply_remote(&live, client.updates_since(&base), 7, &user.id).unwrap();
        assert_eq!(updates.try_recv().unwrap().origin, 7);
        assert!(matches!(events.try_recv().unwrap().msg, ServerMsg::RelationsChanged { .. }));
        assert_eq!(store.markdown(&a.id).unwrap(), "Linked to [[Beta]]");
        assert_eq!(store.relations(&b).unwrap().incoming.len(), 1);

        // A server-side edit reaches the client as an update it can merge.
        hub.edit(&a, &user.id, |doc| {
            doc.put_node(&BoardNode {
                id: "n1".into(),
                kind: NodeKind::Page,
                page_id: Some(b.id.clone()),
                text: String::new(),
                x: 0.0,
                y: 0.0,
                w: 10.0,
                h: 10.0,
                color: None,
                scale: 1.0,
            })?;
            doc.put_node(&BoardNode {
                id: "n2".into(),
                kind: NodeKind::Text,
                page_id: None,
                text: "idea".into(),
                x: 0.0,
                y: 0.0,
                w: 10.0,
                h: 10.0,
                color: None,
                scale: 1.0,
            })?;
            doc.put_edge(&BoardEdge { id: "e1".into(), from: "n2".into(), to: "n1".into(), label: "about".into(), ..Default::default() })
        })
        .unwrap();
        let pushed = updates.try_recv().unwrap();
        assert_eq!(pushed.origin, SERVER_ORIGIN);
        client.import(&pushed.data).unwrap();
        assert_eq!(client.board().edges.len(), 1);
        let incoming = store.relations(&b).unwrap().incoming;
        assert!(incoming.iter().any(|r| r.kind == LinkKind::BoardEdge && r.target_title.as_deref() == Some("idea")));

        // An edit that changes nothing produces no update.
        hub.edit(&a, &user.id, |doc| doc.set_text("Linked to [[Beta]]").map(|_| ())).unwrap();
        assert!(updates.try_recv().is_err());

        // Everything is still there after the documents are dropped from memory.
        drop((live, updates));
        hub.flush();
        assert!(hub.docs.lock().unwrap().is_empty());
        let reopened = Hub::new(store.clone());
        let text = reopened.read(&a, |doc| (doc.text(), doc.board().nodes.len())).unwrap();
        assert_eq!(text, ("Linked to [[Beta]]".to_owned(), 2));
    }
}
