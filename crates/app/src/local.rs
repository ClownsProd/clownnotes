//! A local workspace: the app without a server. Notes stay in files on this
//! computer and every view works unchanged, because this module answers the
//! same REST paths and sync messages as the server (see [`net::Transport`]).
//!
//! On disk, one folder per workspace under the app's data folder
//! (`<data dir>/clownnotes/workspaces/<workspace id>/`):
//!
//! - `workspace.loro` — the page tree ([`WorkspaceDoc`]),
//! - `pages/<page id>.loro` — each page's note and whiteboard ([`PageDoc`]),
//! - `blobs/<file id>` — uploaded files, named by their content's SHA-256.
//!
//! Documents are kept in memory while the app runs and written out (as
//! snapshots, replacing the file atomically) half a second after they change.
//! Relations, the graph and search are computed from memory with
//! [`clown_core::derive`].
//!
//! What only a server has (accounts, sharing, page history, publishing,
//! import and export, GitHub) answers `404`; the views hide those entries
//! when [`net::Api::is_local`] says so.
//!
//! In Google Drive mode the same backend keeps the notes, in a folder per
//! Google account, and [`crate::sync`] exchanges them with Drive through
//! [`LocalBackend::import`], [`LocalBackend::export`] and friends.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use clown_core::derive::{Corpus, PageContent};
use clown_core::tasks::{self, TaskFilter, TickTask};
use clown_core::doc::{DocError, VersionVector};
use clown_core::proto::{ClientMsg, ServerMsg, b64_decode, b64_encode};
use clown_core::workspace_doc::WorkspaceDoc;
use clown_core::*;
use futures::channel::mpsc::UnboundedSender;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::Digest as _;

use crate::net::{self, SocketEvent};

/// How long after a change documents are written to disk.
const FLUSH_EVERY: Duration = Duration::from_millis(500);

const NOT_HERE: &str = "not available in local notes";

/// The local workspaces of this computer, answering like a server.
pub struct LocalBackend {
    root: PathBuf,
    state: Mutex<State>,
    /// This backend itself, for the sync connections it hands out.
    me: Weak<LocalBackend>,
}

struct State {
    spaces: Vec<Space>,
    /// Open sync connections (the app has one).
    listeners: Vec<UnboundedSender<SocketEvent>>,
    /// The person, as `/api/me` tells: the Google account in Drive mode.
    user: User,
    /// When this device's notes were first and last changed since sync
    /// last took them (Drive mode).
    changed: Option<(Instant, Instant)>,
    /// Syncing with Google Drive, in Drive mode.
    sync: Option<crate::sync::Sync>,
    /// Files that came from other devices so far.
    arrived: u64,
}

impl State {
    /// Notes a change made here, for sync to send.
    fn changed_here(&mut self) {
        let now = Instant::now();
        self.changed = Some((self.changed.map_or(now, |(first, _)| first), now));
    }
}

/// A document of a workspace, as sync tells them apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Doc {
    /// The page tree.
    Tree,
    Page(Id),
}

impl Doc {
    pub fn key(&self) -> String {
        match self {
            Doc::Tree => "tree".into(),
            Doc::Page(id) => format!("page:{id}"),
        }
    }
}

/// What of a page's content changed.
struct Changed {
    relations: bool,
    tasks: bool,
}

/// One workspace, loaded.
struct Space {
    dir: PathBuf,
    tree: WorkspaceDoc,
    docs: HashMap<Id, PageDoc>,
    content: HashMap<Id, PageContent>,
    /// Written to disk at the next flush.
    tree_dirty: bool,
    dirty: HashSet<Id>,
}

impl Space {
    fn id(&self) -> Id {
        self.tree.id()
    }

    /// The files, newest first, each with the pages that use it (in the
    /// note or on the whiteboard), live and in the trash.
    fn files(&self) -> Vec<BlobInfo> {
        let pages = self.tree.all_pages();
        let mut files = self.tree.blobs();
        files.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
        for file in &mut files {
            for (id, title, trashed) in &pages {
                let Some(content) = self.content.get(id) else { continue };
                let uses = content.text.contains(&file.id) || content.board.nodes.iter().any(|n| n.text.contains(&file.id));
                if uses {
                    let page = PageBrief { id: id.clone(), title: title.clone() };
                    if *trashed { file.in_trash.push(page) } else { file.used_in.push(page) }
                }
            }
        }
        files
    }

    /// Removes the copies of files deleted here or on another device.
    fn remove_deleted_files(&self) {
        for id in self.tree.deleted_blobs() {
            let file = self.dir.join("blobs").join(&id);
            if file.is_file()
                && let Err(e) = std::fs::remove_file(&file)
            {
                log::warn!("could not remove {}: {e}", file.display());
            }
        }
    }

    /// Forgets the documents of pages deleted for good here or on another
    /// device, and removes their files.
    fn remove_purged_pages(&mut self) {
        for id in self.tree.purged_pages() {
            self.docs.remove(&id);
            self.content.remove(&id);
            self.dirty.remove(&id);
            let file = self.dir.join("pages").join(format!("{id}.loro"));
            if file.is_file()
                && let Err(e) = std::fs::remove_file(&file)
            {
                log::warn!("could not remove {}: {e}", file.display());
            }
        }
    }

    /// Deletes for good the pages that were in the trash long enough; true
    /// when there were some.
    fn purge_old_trash(&mut self) -> bool {
        match self.tree.purge_trash(Some(net::now_ms() - TRASH_KEEP_MS)) {
            Ok(gone) if !gone.is_empty() => {
                self.remove_purged_pages();
                self.tree_dirty = true;
                true
            }
            Ok(_) => false,
            Err(e) => {
                log::warn!("could not empty the old trash: {}", e.0);
                false
            }
        }
    }

    fn doc(&mut self, page: &str) -> &PageDoc {
        self.docs.entry(page.to_owned()).or_default()
    }

    /// Re-reads a page's content after its document changed; true when its
    /// relations may have changed.
    fn refresh(&mut self, page: &str) -> Changed {
        let doc = self.doc(page);
        let content = PageContent::new(doc.text(), doc.board());
        let old = self.content.get(page);
        let changed = Changed {
            relations: old.is_none_or(|old| old.signature() != content.signature()),
            tasks: old.map_or(!content.tasks.is_empty(), |old| old.tasks != content.tasks),
        };
        self.content.insert(page.to_owned(), content);
        self.dirty.insert(page.to_owned());
        changed
    }

    /// A new, empty first workspace.
    fn first(root: &Path) -> Result<Self, String> {
        let id = random_hex(8);
        Self::new(root.join(&id), WorkspaceDoc::new(&id, "My notes").map_err(|e| e.0)?)
    }

    fn new(dir: PathBuf, tree: WorkspaceDoc) -> Result<Self, String> {
        Ok(Space { dir, tree, docs: HashMap::new(), content: HashMap::new(), tree_dirty: true, dirty: HashSet::new() })
    }

    fn load(dir: PathBuf) -> Result<Self, String> {
        let bytes = std::fs::read(dir.join("workspace.loro")).map_err(|e| e.to_string())?;
        let tree = WorkspaceDoc::from_bytes(&bytes).map_err(|e| e.to_string())?;
        let mut space =
            Space { dir, tree, docs: HashMap::new(), content: HashMap::new(), tree_dirty: false, dirty: HashSet::new() };
        if let Ok(entries) = std::fs::read_dir(space.dir.join("pages")) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(id) = path.file_stem().and_then(|s| s.to_str()).filter(|_| path.extension().is_some_and(|e| e == "loro"))
                else {
                    continue;
                };
                match std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| PageDoc::from_bytes(&b).map_err(|e| e.0)) {
                    Ok(doc) => {
                        space.content.insert(id.to_owned(), PageContent::new(doc.text(), doc.board()));
                        space.docs.insert(id.to_owned(), doc);
                    }
                    Err(e) => log::error!("could not read {}: {e}", path.display()),
                }
            }
        }
        space.remove_purged_pages();
        Ok(space)
    }
}

/// An answer to a request: a status and a JSON body.
type Answer = (u16, Vec<u8>);

fn json(value: &impl Serialize) -> Answer {
    (200, serde_json::to_vec(value).unwrap_or_default())
}

fn fail(status: u16, message: impl std::fmt::Display) -> Answer {
    (status, serde_json::to_vec(&ApiError { error: message.to_string() }).unwrap_or_default())
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, Answer> {
    serde_json::from_slice(body).map_err(|e| fail(400, format!("bad request: {e}")))
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the operating system provides randomness");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes a file whole or not at all: to a temporary name, then renamed.
fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, path)
}

/// The person using local notes: there are no accounts.
fn local_user() -> User {
    let name = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default();
    User {
        id: "local".into(),
        username: if name.is_empty() { "local".into() } else { name.clone() },
        display_name: if name.is_empty() { format!("On {}", crate::ui::THIS_DEVICE) } else { name },
        is_admin: false,
        disabled: false,
        github_login: None,
        key_orgs: None,
    }
}

impl LocalBackend {
    /// The local workspaces in the app's data folder; makes a first one,
    /// "My notes", when there is none. Starts writing changes to disk.
    pub fn open_default() -> Result<Arc<Self>, String> {
        let root = crate::folders::data_dir().ok_or("this system has no data folder")?.join("clownnotes").join("workspaces");
        Self::open(root, true)
    }

    /// The workspaces in `root`. With `first`, makes "My notes" when there
    /// is none (Drive mode looks in Drive first, then [`Self::ensure_space`]).
    pub fn open(root: PathBuf, first: bool) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&root).map_err(|e| format!("could not create {}: {e}", root.display()))?;
        let mut spaces = Vec::new();
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root)
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.join("workspace.loro").is_file())
            .collect();
        dirs.sort();
        for dir in dirs {
            match Space::load(dir.clone()) {
                Ok(space) => spaces.push(space),
                Err(e) => log::error!("could not open the workspace in {}: {e}", dir.display()),
            }
        }
        if spaces.is_empty() && first {
            spaces.push(Space::first(&root)?);
        }
        // Every workspace, so not `any`, which would stop at the first.
        let old_trash = spaces.iter_mut().map(|space| space.purge_old_trash()).filter(|purged| *purged).count() > 0;
        let this = Arc::new_cyclic(|me| Self {
            root,
            state: Mutex::new(State { spaces, listeners: Vec::new(), user: local_user(), changed: None, sync: None, arrived: 0 }),
            me: me.clone(),
        });
        if old_trash {
            this.state().changed_here();
        }
        this.flush();
        let weak = Arc::downgrade(&this);
        std::thread::Builder::new()
            .name("clownnotes-local".into())
            .spawn(move || flush_loop(weak))
            .map_err(|e| e.to_string())?;
        Ok(this)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Writes every changed document to disk.
    pub fn flush(&self) {
        let mut writes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        {
            let mut state = self.state();
            for space in &mut state.spaces {
                if std::mem::take(&mut space.tree_dirty) {
                    writes.push((space.dir.join("workspace.loro"), space.tree.snapshot()));
                }
                for id in std::mem::take(&mut space.dirty) {
                    if let Some(doc) = space.docs.get(&id) {
                        writes.push((space.dir.join("pages").join(format!("{id}.loro")), doc.snapshot()));
                    }
                }
            }
        }
        for (path, bytes) in writes {
            if let Err(e) = write_atomically(&path, &bytes) {
                log::error!("could not save {}: {e}", path.display());
            }
        }
    }

    fn broadcast(state: &mut State, msg: ServerMsg) {
        state.listeners.retain(|listener| listener.unbounded_send(SocketEvent::Message(msg.clone())).is_ok());
    }

    // ---- For Drive mode ----

    /// Shows this person instead of the computer's user.
    pub fn set_user(&self, user: User) {
        self.state().user = user;
    }

    /// Keeps the sync engine; it stops when the backend goes.
    pub fn set_sync(&self, sync: crate::sync::Sync) {
        self.state().sync = Some(sync);
    }

    /// How the first round of sync went, once it has (`None` while it runs
    /// or without sync).
    pub fn first_sync(&self) -> Option<Result<(), String>> {
        self.state().sync.as_ref().and_then(|sync| sync.first_round())
    }

    /// Makes the first workspace if there is none; true if it did.
    pub fn ensure_space(&self) -> bool {
        let mut state = self.state();
        if !state.spaces.is_empty() {
            return false;
        }
        match Space::first(&self.root) {
            Ok(space) => {
                state.spaces.push(space);
                state.changed_here();
                true
            }
            Err(e) => {
                log::error!("could not make a workspace: {e}");
                false
            }
        }
    }

    /// The workspaces: id and name.
    pub(crate) fn spaces(&self) -> Vec<(Id, String)> {
        self.state().spaces.iter().map(|s| (s.id(), s.tree.name())).collect()
    }

    /// When notes were first and last changed here since the last
    /// [`Self::take_local_changes`].
    pub(crate) fn local_changes(&self) -> Option<(Instant, Instant)> {
        self.state().changed
    }

    pub(crate) fn take_local_changes(&self) {
        self.state().changed = None;
    }

    /// Asks for another sync round soon (one that failed).
    pub(crate) fn mark_local_change(&self) {
        self.state().changed_here();
    }

    /// Every document of a workspace and its version.
    pub(crate) fn versions(&self, space: &str) -> Vec<(Doc, VersionVector)> {
        let state = self.state();
        let Some(space) = state.spaces.iter().find(|s| s.id() == space) else { return Vec::new() };
        let mut out = vec![(Doc::Tree, space.tree.version())];
        out.extend(space.docs.iter().map(|(id, doc)| (Doc::Page(id.clone()), doc.version())));
        out
    }

    /// A document's snapshot and the version it holds.
    pub(crate) fn export(&self, space: &str, doc: &Doc) -> Option<(Vec<u8>, VersionVector)> {
        let state = self.state();
        let space = state.spaces.iter().find(|s| s.id() == space)?;
        match doc {
            Doc::Tree => Some((space.tree.snapshot(), space.tree.version())),
            Doc::Page(id) => space.docs.get(id).map(|doc| (doc.snapshot(), doc.version())),
        }
    }

    /// Merges another device's copy of a document, and tells the app what
    /// changed. A workspace's tree from elsewhere makes the workspace here.
    /// Returns the document's version before and after.
    pub(crate) fn import(&self, space: &str, doc: &Doc, bytes: &[u8]) -> Result<(VersionVector, VersionVector), String> {
        let mut state = self.state();
        let state = &mut *state;
        let at = match state.spaces.iter().position(|s| s.id() == space) {
            Some(at) => at,
            None if *doc == Doc::Tree => {
                let tree = WorkspaceDoc::from_bytes(bytes).map_err(|e| e.0)?;
                if tree.id() != space {
                    return Err(format!("the file says it belongs to workspace {}", tree.id()));
                }
                let version = tree.version();
                state.spaces.push(Space::new(self.root.join(space), tree)?);
                return Ok((VersionVector::default(), version));
            }
            None => return Err("its workspace is not here yet".into()),
        };
        let space = &mut state.spaces[at];
        match doc {
            Doc::Tree => {
                let before = space.tree.version();
                space.tree.import(bytes).map_err(|e| e.0)?;
                let after = space.tree.version();
                if after != before {
                    space.tree_dirty = true;
                    space.remove_deleted_files();
                    space.remove_purged_pages();
                    let org = space.id();
                    Self::broadcast(state, ServerMsg::TreeChanged { org });
                }
                Ok((before, after))
            }
            // Deleted for good: another device's copy is left alone.
            Doc::Page(page) if space.tree.is_purged(page) => Ok((VersionVector::default(), VersionVector::default())),
            Doc::Page(page) => {
                let page_doc = space.doc(page);
                let before = page_doc.version();
                page_doc.import(bytes).map_err(|e| e.0)?;
                let update = page_doc.updates_since(&before);
                let after = page_doc.version();
                if !update.is_empty() {
                    let changed = space.refresh(page);
                    let org = space.id();
                    // Open pages merge it like an edit from the server.
                    Self::broadcast(state, ServerMsg::Update { page: page.clone(), data: b64_encode(&update) });
                    Self::broadcast(state, ServerMsg::PageChanged { page: page.clone() });
                    if changed.relations {
                        Self::broadcast(state, ServerMsg::RelationsChanged { page: page.clone() });
                    }
                    if changed.tasks {
                        Self::broadcast(state, ServerMsg::TasksChanged { org });
                    }
                }
                Ok((before, after))
            }
        }
    }

    /// Pages of a workspace deleted for good.
    pub(crate) fn purged_pages(&self, space: &str) -> Vec<Id> {
        let state = self.state();
        state.spaces.iter().find(|s| s.id() == space).map(|s| s.tree.purged_pages()).unwrap_or_default()
    }

    /// A workspace's files and whether each is on this computer.
    pub(crate) fn blobs(&self, space: &str) -> Vec<(BlobInfo, bool)> {
        let state = self.state();
        let Some(space) = state.spaces.iter().find(|s| s.id() == space) else { return Vec::new() };
        space.tree.blobs().into_iter().map(|info| {
            let here = space.dir.join("blobs").join(&info.id).is_file();
            (info, here)
        }).collect()
    }

    /// Files deleted on purpose in a workspace.
    pub(crate) fn deleted_blobs(&self, space: &str) -> Vec<Id> {
        let state = self.state();
        state.spaces.iter().find(|s| s.id() == space).map(|s| s.tree.deleted_blobs()).unwrap_or_default()
    }

    pub(crate) fn blob_bytes(&self, space: &str, id: &str) -> Option<Vec<u8>> {
        let dir = self.state().spaces.iter().find(|s| s.id() == space)?.dir.clone();
        std::fs::read(dir.join("blobs").join(id)).ok()
    }

    /// Keeps a file that came from another device.
    pub(crate) fn put_blob(&self, space: &str, id: &str, bytes: &[u8]) {
        let Some(dir) = self.state().spaces.iter().find(|s| s.id() == space).map(|s| s.dir.clone()) else { return };
        match write_atomically(&dir.join("blobs").join(id), bytes) {
            Ok(()) => self.state().arrived += 1,
            Err(e) => log::error!("could not save file {id}: {e}"),
        }
    }

    fn handle(&self, method: &str, path: &str, body: &[u8]) -> Result<Answer, Answer> {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let param = |name: &str| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')))
                .map(crate::page::percent_decode)
        };
        let parts: Vec<&str> = path.trim_start_matches("/api/").split('/').collect();
        let mut state = self.state();
        let state = &mut *state;
        let now = net::now_ms();
        let space_of = |spaces: &Vec<Space>, org: &str| {
            spaces.iter().position(|s| s.id() == org).ok_or_else(|| fail(404, "no such workspace"))
        };
        let space_of_page = |spaces: &Vec<Space>, page: &str| {
            spaces.iter().position(|s| s.tree.contains(page)).ok_or_else(|| fail(404, "no such page"))
        };
        let tree_changed = |state: &mut State, at: usize| {
            state.spaces[at].tree_dirty = true;
            state.changed_here();
            let org = state.spaces[at].id();
            Self::broadcast(state, ServerMsg::TreeChanged { org });
        };
        let bad = |e: DocError| fail(400, e.0);

        Ok(match (method, parts.as_slice()) {
            ("GET", ["info"]) => json(&ServerInfo {
                name: SERVER_NAME.into(),
                version: env!("CARGO_PKG_VERSION").into(),
                github: false,
            }),
            ("GET", ["me"]) => json(&MeResponse {
                user: state.user.clone(),
                orgs: state.spaces.iter().map(|s| Org { id: s.id(), name: s.tree.name() }).collect(),
            }),
            ("POST", ["auth", "logout"]) => (200, Vec::new()),
            ("GET", ["sync"]) => {
                let status = state.sync.as_ref().map(|sync| sync.status()).unwrap_or_default();
                json(&net::SyncStatus { files: state.arrived, ..status })
            }
            ("POST", ["sync", "sign-in"]) => {
                let sync = state.sync.as_ref().ok_or_else(|| fail(404, NOT_HERE))?;
                json(&serde_json::json!({ "url": sync.sign_in_again().map_err(|e| fail(500, e))? }))
            }
            ("POST", ["sync", "now"]) => {
                if let Some(sync) = &state.sync {
                    sync.wake();
                }
                (200, Vec::new())
            }
            ("GET", ["orgs", org, "pages"]) => json(&state.spaces[space_of(&state.spaces, org)?].tree.pages()),
            ("GET", ["orgs", org, "shares"]) => {
                space_of(&state.spaces, org)?;
                json(&Vec::<Id>::new())
            }
            ("POST", ["orgs", org, "pages"]) => {
                let request: CreatePageRequest = parse(body)?;
                let at = space_of(&state.spaces, org)?;
                let space = &mut state.spaces[at];
                let page = space.tree.create(request.parent_id.as_deref(), request.title.as_deref().unwrap_or(""), now).map_err(bad)?;
                if let Some(markdown) = request.markdown.filter(|m| !m.is_empty()) {
                    space.doc(&page.id).set_text(&markdown).map_err(bad)?;
                }
                space.refresh(&page.id);
                tree_changed(state, at);
                json(&page)
            }
            ("GET", ["orgs", org, "trash"]) => json(&Trash {
                pages: state.spaces[space_of(&state.spaces, org)?].tree.trash(),
                keep_days: TRASH_KEEP_DAYS,
                can_delete: true,
            }),
            ("DELETE", ["orgs", org, "trash"]) => {
                let at = space_of(&state.spaces, org)?;
                state.spaces[at].tree.purge_trash(None).map_err(bad)?;
                state.spaces[at].remove_purged_pages();
                tree_changed(state, at);
                (200, Vec::new())
            }
            ("GET", ["orgs", org, "graph"]) => {
                let space = &state.spaces[space_of(&state.spaces, org)?];
                let pages = space.tree.pages();
                json(&Corpus::new(&pages, &space.content).graph())
            }
            ("GET", ["orgs", org, "tasks"]) => {
                let space = &state.spaces[space_of(&state.spaces, org)?];
                let pages = space.tree.pages();
                let filter = TaskFilter { done: param("done").as_deref() == Some("true"), ..Default::default() };
                json(&Corpus::new(&pages, &space.content).tasks(&filter))
            }
            ("POST", ["pages", id, "tasks"]) => {
                let task: TickTask = parse(body)?;
                let at = space_of_page(&state.spaces, id)?;
                let space = &mut state.spaces[at];
                let doc = space.doc(id);
                let before = doc.version();
                if !tasks::tick(doc, &task).map_err(bad)? {
                    return Err(fail(400, "this task has been changed or removed in the meantime"));
                }
                let data = b64_encode(&doc.updates_since(&before));
                space.refresh(id);
                space.tree.touch(id, now).map_err(bad)?;
                space.tree_dirty = true;
                state.changed_here();
                let org = state.spaces[at].id();
                Self::broadcast(state, ServerMsg::Update { page: (*id).to_owned(), data });
                Self::broadcast(state, ServerMsg::PageChanged { page: (*id).to_owned() });
                Self::broadcast(state, ServerMsg::TasksChanged { org });
                (200, Vec::new())
            }
            ("GET", ["orgs", org, "search"]) => {
                let space = &state.spaces[space_of(&state.spaces, org)?];
                let pages = space.tree.pages();
                let limit = param("limit").and_then(|l| l.parse().ok()).unwrap_or(30usize).min(200);
                json(&Corpus::new(&pages, &space.content).search(&param("q").unwrap_or_default(), limit))
            }
            ("POST", ["orgs", org, "blobs"]) => {
                let at = space_of(&state.spaces, org)?;
                let name = param("name").map(|n| n.trim().to_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| "file".into());
                let hash: String = sha2::Sha256::digest(body).iter().take(16).map(|b| format!("{b:02x}")).collect();
                let space = &mut state.spaces[at];
                let file = space.dir.join("blobs").join(&hash);
                if !file.is_file() {
                    write_atomically(&file, body).map_err(|e| fail(500, format!("could not save the file: {e}")))?;
                }
                let info = BlobInfo {
                    id: hash,
                    org_id: space.id(),
                    mime: net::mime_of(&name).into(),
                    name,
                    size: body.len() as i64,
                    created_at: now,
                    created_by: Some(state.user.display_name.clone()),
                    used_in: Vec::new(),
                    in_trash: Vec::new(),
                };
                space.tree.add_blob(&info).map_err(bad)?;
                space.tree_dirty = true;
                state.changed_here();
                json(&info)
            }
            ("GET", ["blobs", id, ..]) => {
                let file = state.spaces.iter().map(|s| s.dir.join("blobs").join(id)).find(|f| f.is_file());
                let file = file.ok_or_else(|| fail(404, "no such file"))?;
                (200, std::fs::read(file).map_err(|e| fail(500, e))?)
            }
            ("GET", ["admin", "storage"]) => json(
                &state
                    .spaces
                    .iter()
                    .map(|s| {
                        let files = s.tree.blobs();
                        OrgStorage {
                            org: Org { id: s.id(), name: s.tree.name() },
                            files: files.len() as i64,
                            bytes: files.iter().map(|f| f.size).sum(),
                            pages: s.tree.pages().len() as i64,
                        }
                    })
                    .collect::<Vec<_>>(),
            ),
            ("GET", ["admin", "orgs", org, "blobs"]) => json(&state.spaces[space_of(&state.spaces, org)?].files()),
            ("POST", ["admin", "orgs", org, "blobs", "delete"]) => {
                let request: DeleteBlobsRequest = parse(body)?;
                let at = space_of(&state.spaces, org)?;
                let space = &mut state.spaces[at];
                let deleted = request.ids.iter().filter(|id| space.tree.delete_blob(id, now).is_ok()).count();
                space.remove_deleted_files();
                space.tree_dirty = true;
                state.changed_here();
                json(&DeleteBlobsResponse { deleted })
            }
            ("DELETE", ["admin", "blobs", id]) => {
                let at = state.spaces.iter().position(|s| s.tree.blob(id).is_some()).ok_or_else(|| fail(404, "no such file"))?;
                let space = &mut state.spaces[at];
                space.tree.delete_blob(id, now).map_err(bad)?;
                space.remove_deleted_files();
                space.tree_dirty = true;
                state.changed_here();
                (200, Vec::new())
            }
            ("POST", ["blob-tickets", id]) => {
                // Opening a file hands the system a copy under its own name.
                let space = state.spaces.iter().find(|s| s.dir.join("blobs").join(id).is_file());
                let space = space.ok_or_else(|| fail(404, "no such file"))?;
                let name = space.tree.blob(id).map(|info| info.name).unwrap_or_else(|| "file".into());
                let name: String = name.chars().map(|c| if matches!(c, '/' | '\\' | ':') { '_' } else { c }).collect();
                let copy = self.root.join(".open").join(id).join(name);
                if !copy.is_file() {
                    std::fs::create_dir_all(copy.parent().unwrap_or(&self.root)).map_err(|e| fail(500, e))?;
                    std::fs::copy(space.dir.join("blobs").join(id), &copy).map_err(|e| fail(500, e))?;
                }
                json(&BlobTicket { path: format!("file://{}", copy.display()) })
            }
            ("GET", ["pages", id]) => {
                let space = &state.spaces[space_of_page(&state.spaces, id)?];
                let meta = space.tree.page(id).map_err(|e| fail(404, e.0))?;
                let pages = space.tree.pages();
                let relations = Corpus::new(&pages, &space.content).relations(&meta);
                let markdown = space.content.get(*id).map(|c| c.text.clone()).unwrap_or_default();
                json(&PageDetail { meta, markdown, relations })
            }
            ("GET", ["pages", id, "relations"]) => {
                let space = &state.spaces[space_of_page(&state.spaces, id)?];
                let meta = space.tree.page(id).map_err(|e| fail(404, e.0))?;
                let pages = space.tree.pages();
                json(&Corpus::new(&pages, &space.content).relations(&meta))
            }
            ("PATCH", ["pages", id]) => {
                let request: UpdatePageRequest = parse(body)?;
                let at = space_of_page(&state.spaces, id)?;
                let before = state.spaces[at].tree.page(id).map_err(|e| fail(404, e.0))?;
                if let Some(whiteboard) = request.whiteboard {
                    state.spaces[at].tree.set_whiteboard(id, whiteboard).map_err(bad)?;
                }
                if let Some(icon) = &request.icon {
                    state.spaces[at].tree.set_icon(id, icon).map_err(bad)?;
                }
                if let Some(title) = &request.title {
                    state.spaces[at].tree.set_title(id, title, now).map_err(bad)?;
                    let after = state.spaces[at].tree.page(id).map_err(bad)?;
                    if links::normalize_title(&after.title) != links::normalize_title(&before.title) {
                        self.rename_links(state, at, &before.title, &after.title);
                    }
                }
                tree_changed(state, at);
                json(&state.spaces[at].tree.page(id).map_err(bad)?)
            }
            ("POST", ["pages", id, "move"]) => {
                let request: MovePageRequest = parse(body)?;
                let at = space_of_page(&state.spaces, id)?;
                state.spaces[at]
                    .tree
                    .move_page(id, request.parent_id.as_deref(), request.after_id.as_deref(), request.append)
                    .map_err(bad)?;
                tree_changed(state, at);
                json(&state.spaces[at].tree.page(id).map_err(bad)?)
            }
            ("DELETE", ["pages", id]) => {
                let at = space_of_page(&state.spaces, id)?;
                state.spaces[at].tree.trash_page(id, now).map_err(bad)?;
                tree_changed(state, at);
                (200, Vec::new())
            }
            ("POST", ["pages", id, "purge"]) => {
                let at = space_of_page(&state.spaces, id)?;
                state.spaces[at].tree.purge(id).map_err(bad)?;
                state.spaces[at].remove_purged_pages();
                tree_changed(state, at);
                (200, Vec::new())
            }
            ("POST", ["pages", id, "restore"]) => {
                let at = space_of_page(&state.spaces, id)?;
                state.spaces[at].tree.restore(id).map_err(bad)?;
                tree_changed(state, at);
                json(&state.spaces[at].tree.page(id).map_err(bad)?)
            }
            _ => fail(404, NOT_HERE),
        })
    }

    /// Keeps `[[Old title]]` links pointing at a renamed page, and sends the
    /// edits to the open page like any other change.
    fn rename_links(&self, state: &mut State, at: usize, old: &str, new: &str) {
        let space = &mut state.spaces[at];
        let pages = space.tree.pages();
        let sources = Corpus::new(&pages, &space.content).pages_linking_to_title(old);
        let mut updates = Vec::new();
        for source in sources {
            let doc = space.doc(&source);
            let before = doc.version();
            let Some(text) = links::rename_wikilinks(&doc.text(), old, new) else { continue };
            if doc.set_text(&text).is_ok() {
                updates.push((source.clone(), b64_encode(&doc.updates_since(&before))));
                space.refresh(&source);
            }
        }
        for (page, data) in updates {
            Self::broadcast(state, ServerMsg::Update { page: page.clone(), data });
            Self::broadcast(state, ServerMsg::PageChanged { page });
        }
    }

    /// A message from the app's sync connection.
    fn receive(&self, msg: ClientMsg, events: &UnboundedSender<SocketEvent>) {
        let mut state = self.state();
        let state = &mut *state;
        match msg {
            ClientMsg::Subscribe { page } => {
                let Some(space) = state.spaces.iter_mut().find(|s| s.tree.contains(&page)) else { return };
                let data = b64_encode(&space.doc(&page).snapshot());
                let _ = events.unbounded_send(SocketEvent::Message(ServerMsg::Snapshot { page, data }));
            }
            ClientMsg::Update { page, data } => {
                let Some(at) = state.spaces.iter().position(|s| s.tree.contains(&page)) else { return };
                let space = &mut state.spaces[at];
                let Some(bytes) = b64_decode(&data) else { return };
                if let Err(e) = space.doc(&page).import(&bytes) {
                    log::error!("page {page}: an update did not import: {e}");
                    return;
                }
                let changed = space.refresh(&page);
                let org = space.id();
                if space.tree.touch(&page, net::now_ms()).is_ok() {
                    space.tree_dirty = true;
                }
                state.changed_here();
                Self::broadcast(state, ServerMsg::PageChanged { page: page.clone() });
                if changed.relations {
                    Self::broadcast(state, ServerMsg::RelationsChanged { page });
                }
                if changed.tasks {
                    Self::broadcast(state, ServerMsg::TasksChanged { org });
                }
            }
            ClientMsg::Ping => {
                let _ = events.unbounded_send(SocketEvent::Message(ServerMsg::Pong));
            }
            ClientMsg::Unsubscribe { .. } | ClientMsg::WatchOrg { .. } | ClientMsg::Cursor { .. } => {}
        }
    }
}

impl Drop for LocalBackend {
    /// Leaving local notes (or the app) saves what the last half second changed.
    fn drop(&mut self) {
        self.flush();
    }
}

fn flush_loop(backend: Weak<LocalBackend>) {
    let mut trash_looked_at = Instant::now();
    loop {
        std::thread::sleep(FLUSH_EVERY);
        let Some(backend) = backend.upgrade() else { return };
        if trash_looked_at.elapsed() > Duration::from_secs(3600) {
            trash_looked_at = Instant::now();
            let mut state = backend.state();
            let old_trash = state.spaces.iter_mut().map(|space| space.purge_old_trash()).filter(|purged| *purged).count() > 0;
            if old_trash {
                state.changed_here();
            }
        }
        backend.flush();
    }
}

impl net::Transport for LocalBackend {
    fn request(&self, method: &str, path: &str, body: Vec<u8>) -> (u16, Vec<u8>) {
        self.handle(method, path, &body).unwrap_or_else(|failure| failure)
    }

    fn connect(&self, events: UnboundedSender<SocketEvent>) -> Box<dyn Fn(String) -> bool + Send> {
        let _ = events.unbounded_send(SocketEvent::Opened);
        self.state().listeners.push(events.clone());
        let backend = self.me.clone();
        Box::new(move |json: String| {
            let Some(backend) = backend.upgrade() else { return false };
            match serde_json::from_str::<ClientMsg>(&json) {
                Ok(msg) => backend.receive(msg, &events),
                Err(e) => log::warn!("local sync: {e}"),
            }
            !events.is_closed()
        })
    }
}

#[cfg(test)]
mod tests {
    use clown_core::tasks::PageTask;
    use futures::channel::mpsc::{UnboundedReceiver, unbounded};

    use super::*;
    use crate::net::Transport as _;

    fn temp_root() -> PathBuf {
        std::env::temp_dir().join(format!("clown-local-{}", random_hex(8)))
    }

    fn call<T: DeserializeOwned>(backend: &LocalBackend, method: &str, path: &str, body: impl Serialize) -> T {
        let body = serde_json::to_vec(&body).unwrap();
        let (status, answer) = backend.request(method, path, body);
        assert_eq!(status, 200, "{method} {path}: {}", String::from_utf8_lossy(&answer));
        serde_json::from_slice(if answer.is_empty() { b"null" } else { &answer }).unwrap()
    }

    fn messages(events: &mut UnboundedReceiver<SocketEvent>) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let SocketEvent::Message(msg) = event {
                out.push(msg);
            }
        }
        out
    }

    #[test]
    fn answers_like_a_server_and_keeps_notes_on_disk() {
        let root = temp_root();
        let backend = LocalBackend::open(root.clone(), true).unwrap();
        let me: MeResponse = call(&backend, "GET", "/api/me", ());
        assert_eq!(me.orgs.len(), 1);
        assert_eq!(me.orgs[0].name, "My notes");
        let org = me.orgs[0].id.clone();
        let (sender, mut events) = unbounded();
        let send = backend.connect(sender);

        let a: PageMeta = call(&backend, "POST", &format!("/api/orgs/{org}/pages"), CreatePageRequest {
            title: Some("Alpha".into()),
            ..Default::default()
        });
        let b: PageMeta = call(&backend, "POST", &format!("/api/orgs/{org}/pages"), CreatePageRequest {
            parent_id: Some(a.id.clone()),
            title: Some("Beta".into()),
            markdown: Some("Part of [[alpha]]; see the Roadmap.".into()),
        });
        assert!(messages(&mut events).iter().any(|m| matches!(m, ServerMsg::TreeChanged { .. })));
        let pages: Vec<PageMeta> = call(&backend, "GET", &format!("/api/orgs/{org}/pages"), ());
        assert_eq!(pages.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(), ["Alpha", "Beta"]);

        let detail: PageDetail = call(&backend, "GET", &format!("/api/pages/{}", b.id), ());
        assert_eq!(detail.relations.ancestors[0].title, "Alpha");
        assert_eq!(detail.relations.outgoing[0].page.as_ref().unwrap().id, a.id);
        let relations: PageRelations = call(&backend, "GET", &format!("/api/pages/{}/relations", a.id), ());
        assert_eq!((relations.children.len(), relations.incoming.len()), (1, 1));
        let hits: Vec<SearchHit> = call(&backend, "GET", &format!("/api/orgs/{org}/search?q=%22ROAD%20map%22"), ());
        assert!(hits.is_empty());
        let hits: Vec<SearchHit> = call(&backend, "GET", &format!("/api/orgs/{org}/search?q=roadmap"), ());
        assert_eq!(hits[0].page.id, b.id);
        let todo: PageMeta = call(&backend, "POST", &format!("/api/orgs/{org}/pages"), CreatePageRequest {
            title: Some("To do".into()),
            markdown: Some("- [ ] later\n- [ ] first due:2026-01-01".into()),
            ..Default::default()
        });
        let listed = || -> Vec<PageTask> { call(&backend, "GET", &format!("/api/orgs/{org}/tasks"), ()) };
        assert_eq!(listed().iter().map(|task| task.line).collect::<Vec<_>>(), [1, 0]);
        let tick = |text: &str| TickTask { node_id: None, line: 0, text: text.into(), done: true };
        call::<()>(&backend, "POST", &format!("/api/pages/{}/tasks", todo.id), tick("later"));
        assert_eq!(listed().len(), 1);
        assert_eq!(backend.request("POST", &format!("/api/pages/{}/tasks", todo.id), serde_json::to_vec(&tick("gone")).unwrap()).0, 400);
        let told = messages(&mut events);
        assert!(told.iter().any(|m| matches!(m, ServerMsg::Update { page, .. } if *page == todo.id)));
        assert!(told.iter().any(|m| matches!(m, ServerMsg::TasksChanged { .. })));
        let _: () = call(&backend, "DELETE", &format!("/api/pages/{}", todo.id), ());
        assert!(listed().is_empty());
        let _: () = call(&backend, "POST", &format!("/api/pages/{}/purge", todo.id), ());

        let graph: OrgGraph = call(&backend, "GET", &format!("/api/orgs/{org}/graph"), ());
        assert_eq!(graph.edges.len(), 2, "parent and wikilink");

        // Renaming keeps links pointing at the page and tells the open page.
        let _: PageMeta = call(&backend, "PATCH", &format!("/api/pages/{}", a.id), UpdatePageRequest {
            title: Some("Alpha one".into()),
            icon: Some("🌱".into()),
            whiteboard: Some(true),
        });
        let detail: PageDetail = call(&backend, "GET", &format!("/api/pages/{}", b.id), ());
        assert_eq!(detail.markdown, "Part of [[Alpha one]]; see the Roadmap.");
        assert!(messages(&mut events).iter().any(|m| matches!(m, ServerMsg::Update { page, .. } if *page == b.id)));

        // Editing through the sync connection, as the editor does.
        assert!(send(serde_json::to_string(&ClientMsg::Subscribe { page: b.id.clone() }).unwrap()));
        let Some(ServerMsg::Snapshot { data, .. }) = messages(&mut events).pop() else { panic!("no snapshot") };
        let doc = PageDoc::from_bytes(&b64_decode(&data).unwrap()).unwrap();
        let before = doc.version();
        doc.set_text("Now links to [[Gamma]].").unwrap();
        let update = ClientMsg::Update { page: b.id.clone(), data: b64_encode(&doc.updates_since(&before)) };
        assert!(send(serde_json::to_string(&update).unwrap()));
        let told = messages(&mut events);
        assert!(told.iter().any(|m| matches!(m, ServerMsg::RelationsChanged { .. })));
        assert!(told.iter().any(|m| matches!(m, ServerMsg::PageChanged { page } if *page == b.id)));

        // Moving, the trash, files and what only a server has.
        let _: PageMeta =
            call(&backend, "POST", &format!("/api/pages/{}/move", b.id), MovePageRequest { append: true, ..Default::default() });
        let _: () = call(&backend, "DELETE", &format!("/api/pages/{}", a.id), ());
        let trash: Trash = call(&backend, "GET", &format!("/api/orgs/{org}/trash"), ());
        assert_eq!((trash.pages.len(), trash.keep_days, trash.can_delete), (1, TRASH_KEEP_DAYS, true));
        let restored: PageMeta = call(&backend, "POST", &format!("/api/pages/{}/restore", a.id), ());
        assert_eq!(restored.icon.as_deref(), Some("🌱"));
        // Deleting for good takes the page's file with it.
        let doomed: PageMeta = call(&backend, "POST", &format!("/api/orgs/{org}/pages"), CreatePageRequest {
            title: Some("Doomed".into()),
            markdown: Some("bye".into()),
            ..Default::default()
        });
        backend.flush();
        let file = root.join(&org).join("pages").join(format!("{}.loro", doomed.id));
        assert!(file.is_file());
        let _: () = call(&backend, "DELETE", &format!("/api/pages/{}", doomed.id), ());
        let _: () = call(&backend, "POST", &format!("/api/pages/{}/purge", doomed.id), ());
        assert!(!file.is_file());
        let trash: Trash = call(&backend, "GET", &format!("/api/orgs/{org}/trash"), ());
        assert!(trash.pages.is_empty());
        assert_eq!(backend.request("GET", &format!("/api/pages/{}", doomed.id), Vec::new()).0, 404);
        let _: () = call(&backend, "DELETE", &format!("/api/orgs/{org}/trash"), ());
        let (status, body) = backend.request("POST", &format!("/api/orgs/{org}/blobs?name=hello%20there.txt"), b"hi".to_vec());
        assert_eq!(status, 200);
        let info: BlobInfo = serde_json::from_slice(&body).unwrap();
        assert_eq!((info.name.as_str(), info.mime.as_str(), info.size), ("hello there.txt", "text/plain", 2));
        assert_eq!(backend.request("GET", &info.path(), Vec::new()), (200, b"hi".to_vec()));
        let files: Vec<BlobInfo> = call(&backend, "GET", &format!("/api/admin/orgs/{org}/blobs"), ());
        assert!(files[0].unused());
        let _: PageMeta = call(&backend, "POST", &format!("/api/orgs/{org}/pages"), CreatePageRequest {
            title: Some("Uses it".into()),
            markdown: Some(format!("[file]({})", info.path())),
            ..Default::default()
        });
        let files: Vec<BlobInfo> = call(&backend, "GET", &format!("/api/admin/orgs/{org}/blobs"), ());
        assert_eq!(files[0].used_in[0].title, "Uses it");
        let storage: Vec<OrgStorage> = call(&backend, "GET", "/api/admin/storage", ());
        assert_eq!((storage[0].files, storage[0].bytes), (1, 2));
        let ticket: BlobTicket = call(&backend, "POST", &format!("/api/blob-tickets/{}", info.id), ());
        assert!(ticket.path.starts_with("file://") && ticket.path.ends_with("/hello there.txt"), "{}", ticket.path);
        assert_eq!(backend.request("GET", "/api/admin/users", Vec::new()).0, 404);

        // Everything is there after reopening from disk.
        backend.flush();
        drop(send);
        drop(backend);
        let again = LocalBackend::open(root.clone(), true).unwrap();
        let pages: Vec<PageMeta> = call(&again, "GET", &format!("/api/orgs/{org}/pages"), ());
        let titles: Vec<_> = pages.iter().map(|p| (p.title.as_str(), p.parent_id.is_some())).collect();
        assert_eq!(titles, [("Alpha one", false), ("Beta", false), ("Uses it", false)]);
        let detail: PageDetail = call(&again, "GET", &format!("/api/pages/{}", b.id), ());
        assert_eq!(detail.markdown, "Now links to [[Gamma]].");
        assert_eq!(detail.relations.outgoing[0].target_title.as_deref(), Some("Gamma"));
        assert_eq!(again.request("GET", &info.path(), Vec::new()).1, b"hi");
        let _ = std::fs::remove_dir_all(root);
    }
}
