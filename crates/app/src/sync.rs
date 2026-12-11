//! Syncing local notes through Google Drive (desktop app).
//!
//! Every device keeps the whole workspace on disk (see [`crate::local`]) and
//! writes only its **own** files to Drive: a snapshot of each document it
//! changed. It reads the other devices' files and merges them in; the
//! documents are CRDTs, so the order and the overlap do not matter and
//! there are never write conflicts.
//!
//! In Drive, visible so the person can see and back it up:
//!
//! ```text
//! ClownNotes/<workspace name>/
//!   clownnotes-workspace.json            { "id", "name", "format": 1 }
//!   replicas/device-<id>/workspace.loro  the page tree, as this device has it
//!   replicas/device-<id>/pages/<page id>.loro
//!   blobs/<file id>-<file name>          uploaded files (never change)
//! ```
//!
//! Sync finds files by their app properties, not by these names: all of
//! them carry `app=clownnotes`, `space=<workspace id>` and a `kind`
//! (`root`, `workspace`, `marker`, `replicas`, `device`, `pages`, `tree`,
//! `page`, `blobs`, `blob`), plus `device`, `page` or `blob` where it
//! applies. Drive's change feed says what changed since the last look, so
//! an idle poll is one small request.
//!
//! What is known about Drive (folder and file ids, what was uploaded and
//! merged) is kept in `sync.json` next to the workspaces. A document needs
//! uploading when its version differs from the one last uploaded; merging
//! in another device's file does not make it need uploading.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use clown_core::Id;
use clown_core::doc::VersionVector;
use clown_core::proto::{b64_decode, b64_encode};
use serde::{Deserialize, Serialize};

use crate::drive::{Account, Drive, DriveError, DriveHttp, DriveResult, File, props};
use crate::google::{self, Grant};
use crate::local::{Doc, LocalBackend};
use crate::net::{self, SyncState, SyncStatus};

/// How often Drive is asked for changes while the app is open.
const POLL_EVERY: Duration = Duration::from_secs(15);
/// Changes go up this long after the last edit…
const QUIET: Duration = Duration::from_secs(3);
/// …or this long after the first one not yet sent, whichever comes first.
const AT_MOST: Duration = Duration::from_secs(10);
/// The longest wait between tries while Drive cannot be reached.
const MAX_BACKOFF: Duration = Duration::from_secs(120);

const APP: &str = "clownnotes";

/// Settings holding the Google sign-in of Drive mode.
pub const SETTING_REFRESH: &str = "google_refresh";
pub const SETTING_ACCOUNT: &str = "google_account";

/// What `sync.json` keeps between runs.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// This device's id: its replica files are the ones it writes.
    device: String,
    /// Drive's change-feed position.
    #[serde(default)]
    token: Option<String>,
    /// The `ClownNotes` folder.
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    spaces: BTreeMap<Id, SavedSpace>,
}

#[derive(Default, Serialize, Deserialize)]
struct SavedSpace {
    /// Folder ids by kind (`workspace`, `replicas`, `device`, `pages`, `blobs`).
    #[serde(default)]
    folders: BTreeMap<String, String>,
    /// This device's replica files, by document key.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// Version (encoded, base64) of each document as last uploaded.
    #[serde(default)]
    uploaded: BTreeMap<String, String>,
    /// Content checksum of each other device's file as last merged.
    #[serde(default)]
    merged: BTreeMap<String, String>,
    /// Files in Drive's `blobs` folder: file id → Drive file id.
    #[serde(default)]
    blobs: BTreeMap<String, String>,
}

impl SavedSpace {
    fn uploaded(&self, key: &str) -> VersionVector {
        self.uploaded
            .get(key)
            .and_then(|vv| b64_decode(vv))
            .and_then(|bytes| VersionVector::decode(&bytes).ok())
            .unwrap_or_default()
    }

    fn set_uploaded(&mut self, key: String, version: &VersionVector) {
        self.uploaded.insert(key, b64_encode(&version.encode()));
    }
}

/// The sync engine's state, shared by its thread and the app.
struct Shared {
    status: Mutex<SyncStatus>,
    stop: AtomicBool,
    /// Ask Drive for changes now (the window came back into focus).
    wake: AtomicBool,
    /// A new sign-in, to switch to.
    new_drive: Mutex<Option<Arc<dyn Drive>>>,
    /// How the first round went: `None` until it ended.
    first: Mutex<Option<Result<(), String>>>,
    grant: Grant,
    account: Account,
}

/// The app's handle on the sync engine; dropping it stops the engine.
pub struct Sync {
    shared: Arc<Shared>,
}

impl Drop for Sync {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

impl Sync {
    pub fn status(&self) -> SyncStatus {
        self.shared.status.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// How the first round with Drive went, once it has.
    pub fn first_round(&self) -> Option<Result<(), String>> {
        self.shared.first.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Looks for changes now instead of at the next poll.
    pub fn wake(&self) {
        self.shared.wake.store(true, Ordering::Relaxed);
    }

    /// Starts signing in to Google again (after the sign-in was revoked or
    /// expired), and switches sync to the new sign-in once it is done. Only
    /// the same Google account is accepted. On the desktop this returns the
    /// address to open in the browser; on Android, where Google shows its
    /// own screens, nothing.
    pub fn sign_in_again(&self) -> Result<String, String> {
        let shared = Arc::downgrade(&self.shared);
        // The new sign-in, its account, and the refresh token to keep (desktop).
        type Outcome = Result<(DriveHttp, Account, Option<String>), String>;
        let (url, sign_in): (String, Box<dyn FnOnce() -> Outcome + Send>) = match &self.shared.grant {
            Grant::Refresh { client, .. } => {
                let sign_in = google::SignIn::start(client.clone())?;
                let url = sign_in.url.clone();
                let client = client.clone();
                let stop = Arc::new(AtomicBool::new(false));
                (
                    url,
                    Box::new(move || {
                        let tokens = sign_in.wait(&stop)?;
                        let grant = Grant::Refresh { client, token: tokens.refresh.clone() };
                        let drive = DriveHttp::new(grant, Some((tokens.access, tokens.expires)));
                        let account = drive.about().map_err(|e| e.to_string())?;
                        Ok((drive, account, Some(tokens.refresh)))
                    }),
                )
            }
            #[cfg(target_os = "android")]
            Grant::Phone { email } => {
                let email = email.clone();
                (
                    String::new(),
                    Box::new(move || {
                        let token = crate::google_android::authorize(Some(&email), true).map_err(|e| e.to_string())?;
                        let drive = DriveHttp::new(
                            Grant::Phone { email },
                            Some((token, std::time::Instant::now() + std::time::Duration::from_secs(45 * 60))),
                        );
                        let account = drive.about().map_err(|e| e.to_string())?;
                        Ok((drive, account, None))
                    }),
                )
            }
        };
        std::thread::Builder::new()
            .name("clownnotes-google".into())
            .spawn(move || {
                let outcome = sign_in();
                let Some(shared) = shared.upgrade() else { return };
                let mut status = shared.status.lock().unwrap_or_else(|p| p.into_inner());
                match outcome {
                    Ok((_, account, _)) if account.id != shared.account.id => {
                        status.message = Some(format!(
                            "That was {}; these notes belong to {}. Sign in with that account.",
                            account.email, shared.account.email
                        ));
                    }
                    Ok((drive, _, refresh)) => {
                        if let Some(refresh) = refresh {
                            net::save_setting(SETTING_REFRESH, Some(&refresh));
                        }
                        *shared.new_drive.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(drive));
                        status.message = None;
                    }
                    Err(error) => status.message = Some(error),
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(url)
    }
}

/// Starts syncing `backend` (whose workspaces live in `root`) with `drive`.
pub fn start(backend: &Arc<LocalBackend>, root: &Path, drive: Arc<dyn Drive>, grant: Grant, account: Account) -> Sync {
    let shared = Arc::new(Shared {
        status: Mutex::new(SyncStatus { state: SyncState::Syncing, account: account.email.clone(), ..Default::default() }),
        stop: AtomicBool::new(false),
        wake: AtomicBool::new(false),
        new_drive: Mutex::new(None),
        first: Mutex::new(None),
        grant,
        account,
    });
    let engine = Engine::open(root, drive);
    let (weak, thread_shared) = (Arc::downgrade(backend), shared.clone());
    if let Err(e) = std::thread::Builder::new().name("clownnotes-sync".into()).spawn(move || run(thread_shared, weak, engine)) {
        log::error!("could not start syncing: {e}");
    }
    Sync { shared }
}

fn run(shared: Arc<Shared>, backend: Weak<LocalBackend>, mut engine: Engine) {
    let mut next_pull = Instant::now();
    let mut backoff = POLL_EVERY;
    // Edits made while the app was closed or offline go up at once.
    let mut push_now = true;
    let set = |state: SyncState, message: Option<String>| {
        let mut status = shared.status.lock().unwrap_or_else(|p| p.into_inner());
        status.state = state;
        if message.is_some() || state != SyncState::SignedOut {
            status.message = message;
        }
    };
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(backend) = backend.upgrade() else { return };
        if let Some(drive) = shared.new_drive.lock().unwrap_or_else(|p| p.into_inner()).take() {
            engine.drive = drive;
            set(SyncState::Syncing, None);
            (next_pull, push_now) = (Instant::now(), true);
        }
        let signed_out = shared.status.lock().unwrap_or_else(|p| p.into_inner()).state == SyncState::SignedOut;
        let now = Instant::now();
        let edits = backend.local_changes();
        let due_push = push_now || edits.is_some_and(|(first, last)| now - last >= QUIET || now - first >= AT_MOST);
        let due_pull = now >= next_pull || shared.wake.swap(false, Ordering::Relaxed);
        if !signed_out && (due_push || due_pull) {
            let first = shared.first.lock().unwrap_or_else(|p| p.into_inner());
            // Only sending, or the first look, shows; a quiet check does not.
            if due_push || first.is_none() {
                set(SyncState::Syncing, None);
            }
            if due_push {
                backend.take_local_changes();
            }
            drop(first);
            let outcome = engine.pull(&backend).and_then(|()| engine.push(&backend));
            engine.save();
            let mut first = shared.first.lock().unwrap_or_else(|p| p.into_inner());
            match outcome {
                Ok(()) => {
                    set(SyncState::Synced, None);
                    (next_pull, backoff, push_now) = (Instant::now() + POLL_EVERY, POLL_EVERY, false);
                    first.get_or_insert(Ok(()));
                }
                Err(error) => {
                    log::warn!("sync: {error}");
                    let state = if error == DriveError::SignedOut { SyncState::SignedOut } else { SyncState::Offline };
                    set(state, Some(error.to_string()));
                    next_pull = Instant::now() + backoff;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    // What did not go up goes at the next try.
                    push_now = false;
                    if due_push {
                        backend.mark_local_change();
                    }
                    first.get_or_insert(Err(error.to_string()));
                }
            }
        }
        drop(backend);
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The sync work itself, separate from the thread so tests can drive it.
struct Engine {
    drive: Arc<dyn Drive>,
    saved: Saved,
    path: PathBuf,
}

/// The order to take files in: where uploaded files are, then trees (they
/// make workspaces and pages exist, and list the files), then pages.
fn rank(file: &File) -> u8 {
    match file.props.get("kind").map(String::as_str) {
        Some("blob") => 0,
        Some("tree") => 1,
        Some("page") => 2,
        _ => 3,
    }
}

impl Engine {
    fn open(root: &Path, drive: Arc<dyn Drive>) -> Self {
        let path = root.join("sync.json");
        let mut saved: Saved =
            std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        if saved.device.is_empty() {
            let mut bytes = [0u8; 8];
            getrandom::fill(&mut bytes).expect("the operating system provides randomness");
            saved.device = bytes.iter().map(|b| format!("{b:02x}")).collect();
        }
        Self { drive, saved, path }
    }

    fn save(&self) {
        let Ok(json) = serde_json::to_vec_pretty(&self.saved) else { return };
        let temp = self.path.with_extension("tmp");
        if let Err(e) = std::fs::write(&temp, json).and_then(|()| std::fs::rename(&temp, &self.path)) {
            log::error!("could not save {}: {e}", self.path.display());
        }
    }

    fn space(&mut self, id: &str) -> &mut SavedSpace {
        self.saved.spaces.entry(id.to_owned()).or_default()
    }

    // ---- Down: other devices' changes ----

    /// Merges what changed in Drive since the last look.
    fn pull(&mut self, backend: &LocalBackend) -> DriveResult<()> {
        let (files, token) = match self.saved.token.clone() {
            Some(token) => match self.drive.changes(&token) {
                Ok(changes) => changes,
                Err(DriveError::Missing) => self.everything()?,
                Err(e) => return Err(e),
            },
            None => self.everything()?,
        };
        let mut files: Vec<File> = files.into_iter().filter(|f| f.props.get("app").is_some_and(|a| a == APP)).collect();
        files.sort_by_key(rank);
        // Files are downloaded before pages change, so a picture added on
        // another device is here when an open page shows it.
        let mut fetched = false;
        for file in &files {
            if rank(file) >= 2 && !fetched {
                self.fetch_blobs(backend)?;
                fetched = true;
            }
            self.take(backend, file)?;
        }
        if !fetched {
            self.fetch_blobs(backend)?;
        }
        // Only now: a failure above looks at the same changes again.
        self.saved.token = Some(token);
        Ok(())
    }

    /// All of this app's files, for a first look or when the change feed
    /// lost its place; and the feed position from before the listing.
    fn everything(&self) -> DriveResult<(Vec<File>, String)> {
        let token = self.drive.start_token()?;
        Ok((self.drive.find(&[("app", APP)])?, token))
    }

    fn take(&mut self, backend: &LocalBackend, file: &File) -> DriveResult<()> {
        let get = |key: &str| file.props.get(key).cloned().unwrap_or_default();
        let (space, kind) = (get("space"), get("kind"));
        if space.is_empty() {
            return Ok(());
        }
        match kind.as_str() {
            "blob" => {
                self.space(&space).blobs.insert(get("blob"), file.id.clone());
            }
            "tree" | "page" => {
                let doc = if kind == "tree" { Doc::Tree } else { Doc::Page(get("page")) };
                if get("device") == self.saved.device {
                    self.space(&space).files.insert(doc.key(), file.id.clone());
                    return Ok(());
                }
                let md5 = file.md5.clone().unwrap_or_default();
                if self.space(&space).merged.get(&file.id) == Some(&md5) {
                    return Ok(());
                }
                let bytes = match self.drive.download(&file.id) {
                    Ok(bytes) => bytes,
                    Err(DriveError::Missing) => return Ok(()),
                    Err(e) => return Err(e),
                };
                match backend.import(&space, &doc, &bytes) {
                    Ok((before, after)) => {
                        let saved = self.space(&space);
                        // Already up to date before: what came in is in the
                        // other device's file, no need to send it back.
                        if saved.uploaded(&doc.key()) == before {
                            saved.set_uploaded(doc.key(), &after);
                        }
                        saved.merged.insert(file.id.clone(), md5);
                    }
                    // A page of a workspace whose tree has not arrived yet:
                    // left for the next full look.
                    Err(e) => log::warn!("sync: {} of {space} not merged: {e}", doc.key()),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Downloads files added on other devices.
    fn fetch_blobs(&mut self, backend: &LocalBackend) -> DriveResult<()> {
        for (space, _) in backend.spaces() {
            for (info, here) in backend.blobs(&space) {
                if here {
                    continue;
                }
                let Some(file) = self.space(&space).blobs.get(&info.id).cloned() else { continue };
                match self.drive.download(&file) {
                    Ok(bytes) => backend.put_blob(&space, &info.id, &bytes),
                    Err(DriveError::Missing) => {
                        self.space(&space).blobs.remove(&info.id);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    // ---- Up: this device's changes ----

    fn push(&mut self, backend: &LocalBackend) -> DriveResult<()> {
        for (space, name) in backend.spaces() {
            match self.push_space(backend, &space, &name) {
                // A folder was deleted in Drive: they are made again next time.
                Err(DriveError::Missing) => {
                    self.saved.root = None;
                    self.space(&space).folders.clear();
                    return Err(DriveError::Net("ClownNotes folders were missing in Google Drive".into()));
                }
                outcome => outcome?,
            }
        }
        Ok(())
    }

    fn push_space(&mut self, backend: &LocalBackend, space: &str, name: &str) -> DriveResult<()> {
        let space = space.to_owned();
        let stale: Vec<Doc> = backend
            .versions(&space)
            .into_iter()
            .filter(|(doc, version)| self.space(&space).uploaded(&doc.key()) != *version)
            .map(|(doc, _)| doc)
            .collect();
        let blobs: Vec<_> = backend
            .blobs(&space)
            .into_iter()
            .filter(|(info, here)| *here && !self.space(&space).blobs.contains_key(&info.id))
            .map(|(info, _)| info)
            .collect();
        // Files deleted on purpose (here or elsewhere) go to Drive's trash.
        let gone: Vec<(Id, String)> = backend
            .deleted_blobs(&space)
            .into_iter()
            .filter_map(|id| self.space(&space).blobs.get(&id).cloned().map(|file| (id, file)))
            .collect();
        for (id, file) in gone {
            match self.drive.trash(&file) {
                Ok(()) | Err(DriveError::Missing) => {
                    self.space(&space).blobs.remove(&id);
                }
                Err(e) => return Err(e),
            }
        }
        // This device's copies of pages deleted for good go too.
        let purged: Vec<(String, String)> = backend
            .purged_pages(&space)
            .into_iter()
            .filter_map(|id| {
                let key = Doc::Page(id).key();
                self.space(&space).files.get(&key).cloned().map(|file| (key, file))
            })
            .collect();
        for (key, file) in purged {
            match self.drive.trash(&file) {
                Ok(()) | Err(DriveError::Missing) => {
                    self.space(&space).files.remove(&key);
                }
                Err(e) => return Err(e),
            }
        }
        if stale.is_empty() && blobs.is_empty() {
            return Ok(());
        }
        self.folders(&space, name)?;
        // Files first: other devices then find them when a page uses them.
        for info in blobs {
            let Some(bytes) = backend.blob_bytes(&space, &info.id) else { continue };
            let folder = self.space(&space).folders["blobs"].clone();
            let name = format!("{}-{}", info.id, info.name);
            let file = self.drive.create_file(
                &name,
                &folder,
                props(&[("app", APP), ("space", &space), ("kind", "blob"), ("blob", &info.id)]),
                &bytes,
            )?;
            self.space(&space).blobs.insert(info.id.clone(), file.id);
        }
        for doc in stale {
            let Some((bytes, version)) = backend.export(&space, &doc) else { continue };
            self.upload(&space, &doc, &bytes)?;
            self.space(&space).set_uploaded(doc.key(), &version);
        }
        Ok(())
    }

    /// Writes this device's replica of one document.
    fn upload(&mut self, space: &str, doc: &Doc, bytes: &[u8]) -> DriveResult<()> {
        let key = doc.key();
        if let Some(id) = self.space(space).files.get(&key).cloned() {
            match self.drive.update_file(&id, bytes) {
                Ok(_) => return Ok(()),
                // Deleted in Drive: write it anew.
                Err(DriveError::Missing) => {
                    self.space(space).files.remove(&key);
                }
                Err(e) => return Err(e),
            }
        }
        let device = self.saved.device.clone();
        let (name, folder, props) = match doc {
            Doc::Tree => (
                "workspace.loro".to_owned(),
                self.space(space).folders["device"].clone(),
                props(&[("app", APP), ("space", space), ("kind", "tree"), ("device", &device)]),
            ),
            Doc::Page(page) => (
                format!("{page}.loro"),
                self.space(space).folders["pages"].clone(),
                props(&[("app", APP), ("space", space), ("kind", "page"), ("device", &device), ("page", page)]),
            ),
        };
        let file = self.drive.create_file(&name, &folder, props, bytes)?;
        self.space(space).files.insert(key, file.id);
        Ok(())
    }

    /// Makes sure the folders this device writes into exist.
    fn folders(&mut self, space: &str, name: &str) -> DriveResult<()> {
        let device = self.saved.device.clone();
        let root = match self.saved.root.clone() {
            Some(root) => root,
            None => {
                let root = self.folder(&[("app", APP), ("kind", "root")], "ClownNotes", None)?;
                self.saved.root = Some(root.clone());
                root
            }
        };
        let known = |this: &mut Self, kind: &str| this.space(space).folders.get(kind).cloned();
        if known(self, "workspace").is_none() {
            let wanted = [("app", APP), ("kind", "workspace"), ("space", space)];
            let found = self.drive.find(&wanted)?.into_iter().next();
            let id = match found {
                Some(folder) => folder.id,
                None => {
                    let folder = self.drive.create_folder(name, Some(&root), props(&wanted))?;
                    let marker = serde_json::json!({ "id": space, "name": name, "format": 1 }).to_string();
                    self.drive.create_file(
                        "clownnotes-workspace.json",
                        &folder.id,
                        props(&[("app", APP), ("kind", "marker"), ("space", space)]),
                        marker.as_bytes(),
                    )?;
                    folder.id
                }
            };
            self.space(space).folders.insert("workspace".into(), id);
        }
        let device_name = format!("device-{device}");
        // Kind, name, parent's kind, and whether it is this device's own.
        let steps = [
            ("replicas", "replicas", "workspace", false),
            ("device", device_name.as_str(), "replicas", true),
            ("pages", "pages", "device", true),
            ("blobs", "blobs", "workspace", false),
        ];
        for (kind, folder_name, parent, own) in steps {
            if known(self, kind).is_some() {
                continue;
            }
            let parent = known(self, parent).expect("parents come first");
            let mut wanted = vec![("app", APP), ("kind", kind), ("space", space)];
            if own {
                wanted.push(("device", &device));
            }
            let id = self.folder(&wanted, folder_name, Some(&parent))?;
            self.space(space).folders.insert(kind.into(), id);
        }
        Ok(())
    }

    /// The folder with these properties, made if there is none.
    fn folder(&self, wanted: &[(&str, &str)], name: &str, parent: Option<&str>) -> DriveResult<String> {
        if let Some(folder) = self.drive.find(wanted)?.into_iter().next() {
            return Ok(folder.id);
        }
        Ok(self.drive.create_folder(name, parent, props(wanted))?.id)
    }
}

/// A Drive sign-in as kept in the settings.
pub fn saved_account() -> Option<Account> {
    #[derive(Deserialize)]
    struct Saved {
        id: String,
        name: String,
        email: String,
    }
    let saved: Saved = serde_json::from_str(&net::load_setting(SETTING_ACCOUNT)?).ok()?;
    Some(Account { id: saved.id, name: saved.name, email: saved.email })
}

pub fn save_account(account: Option<&Account>) {
    let json = account.map(|a| serde_json::json!({ "id": a.id, "name": a.name, "email": a.email }).to_string());
    net::save_setting(SETTING_ACCOUNT, json.as_deref());
}

/// Signs out of Google Drive mode: forgets the sign-in here and asks Google
/// to forget it too. The notes stay on this device for the next sign-in.
pub fn forget_sign_in() {
    let refresh = net::load_setting(SETTING_REFRESH);
    net::save_setting(SETTING_REFRESH, None);
    #[cfg(target_os = "android")]
    if let Some(account) = saved_account() {
        std::thread::spawn(move || crate::google_android::revoke(&account.email));
    }
    save_account(None);
    if let Some(token) = refresh {
        std::thread::spawn(move || google::revoke(&token));
    }
}

/// Where the signed-in account's access comes from: the desktop's refresh
/// token (with the Google client it belongs to), or on Android Google Play
/// services.
pub fn saved_grant(account: &Account) -> Option<Grant> {
    #[cfg(target_os = "android")]
    {
        Some(Grant::Phone { email: account.email.clone() })
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = account;
        Some(Grant::Refresh { client: google::client()?, token: net::load_setting(SETTING_REFRESH)? })
    }
}

/// Where a Google account's workspaces are kept on this computer.
pub fn account_root(account: &Account) -> Option<PathBuf> {
    let name: String = account.id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    Some(crate::folders::data_dir()?.join("clownnotes").join("drive").join(if name.is_empty() { "account".into() } else { name }))
}

#[cfg(test)]
mod tests {
    use clown_core::*;
    use serde::de::DeserializeOwned;

    use super::*;
    use crate::drive::memory::MemoryDrive;
    use crate::net::Transport as _;

    fn call<T: DeserializeOwned>(backend: &LocalBackend, method: &str, path: &str, body: impl Serialize) -> T {
        let (status, answer) = backend.request(method, path, serde_json::to_vec(&body).unwrap());
        assert_eq!(status, 200, "{method} {path}: {}", String::from_utf8_lossy(&answer));
        serde_json::from_slice(if answer.is_empty() { b"null" } else { &answer }).unwrap()
    }

    /// One device: its own folder on disk and its own engine.
    struct Device {
        root: PathBuf,
        backend: Arc<LocalBackend>,
        engine: Engine,
    }

    impl Device {
        fn new(drive: &Arc<MemoryDrive>) -> Self {
            let root = std::env::temp_dir().join(format!("clown-sync-{}", crate::local::random_hex(8)));
            let backend = LocalBackend::open(root.clone(), false).unwrap();
            let engine = Engine::open(&root, drive.clone());
            Self { root, backend, engine }
        }

        fn round(&mut self) -> DriveResult<()> {
            self.engine.pull(&self.backend).and_then(|()| self.engine.push(&self.backend))
        }

        fn org(&self) -> Id {
            self.backend.spaces()[0].0.clone()
        }

        fn titles(&self) -> Vec<(String, Option<String>)> {
            let pages: Vec<PageMeta> = call(&self.backend, "GET", &format!("/api/orgs/{}/pages", self.org()), ());
            let title = |id: &Option<Id>| id.as_ref().map(|id| pages.iter().find(|p| &p.id == id).unwrap().title.clone());
            pages.iter().map(|p| (p.title.clone(), title(&p.parent_id))).collect()
        }

        fn text(&self, page: &str) -> String {
            call::<PageDetail>(&self.backend, "GET", &format!("/api/pages/{page}"), ()).markdown
        }

        fn write(&self, page: &str, text: &str) {
            let (sender, _events) = futures::channel::mpsc::unbounded();
            let send = self.backend.connect(sender);
            let doc = PageDoc::new();
            if let Some((bytes, _)) = self.backend.export(&self.org(), &Doc::Page(page.into())) {
                doc.import(&bytes).unwrap();
            }
            let before = doc.version();
            doc.set_text(text).unwrap();
            let update = proto::ClientMsg::Update { page: page.into(), data: b64_encode(&doc.updates_since(&before)) };
            assert!(send(serde_json::to_string(&update).unwrap()));
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn two_devices_share_notes_through_drive() {
        let drive = Arc::new(MemoryDrive::default());
        let mut a = Device::new(&drive);
        let mut b = Device::new(&drive);

        // The first device finds nothing and starts the first workspace.
        a.round().unwrap();
        assert!(a.backend.spaces().is_empty());
        assert!(a.backend.ensure_space());
        let org = a.org();
        let plans: PageMeta =
            call(&a.backend, "POST", &format!("/api/orgs/{org}/pages"), CreatePageRequest { title: Some("Plans".into()), ..Default::default() });
        a.write(&plans.id, "Grow [[Garden]] things.");
        let (status, body) = a.backend.request("POST", &format!("/api/orgs/{org}/blobs?name=seed.txt"), b"seeds".to_vec());
        assert_eq!(status, 200);
        let file: BlobInfo = serde_json::from_slice(&body).unwrap();
        a.round().unwrap();
        // The file is in Drive before the page that shows it.
        let names = drive.names();
        let at = |name: &str| names.iter().position(|n| n == name).unwrap_or_else(|| panic!("{name} in {names:?}"));
        assert!(at(&format!("{}-seed.txt", file.id)) < at(&format!("{}.loro", plans.id)));

        // The second device sees the same workspace, page, text and file.
        b.round().unwrap();
        assert_eq!(b.org(), org);
        assert_eq!(b.titles(), [("Plans".to_owned(), None)]);
        assert_eq!(b.text(&plans.id), "Grow [[Garden]] things.");
        assert_eq!(b.backend.request("GET", &file.path(), Vec::new()), (200, b"seeds".to_vec()));
        // Taking in a's work does not make b send it back.
        let files = drive.file_count();
        b.round().unwrap();
        assert_eq!(drive.file_count(), files);

        // Edits on both while apart: a page moved on one and renamed on the
        // other ends up moved and renamed; texts merge.
        let garden: PageMeta =
            call(&a.backend, "POST", &format!("/api/orgs/{org}/pages"), CreatePageRequest { title: Some("Garden".into()), ..Default::default() });
        a.round().unwrap();
        b.round().unwrap();
        drive.offline.store(true, Ordering::Relaxed);
        let _: PageMeta = call(&a.backend, "POST", &format!("/api/pages/{}/move", garden.id), MovePageRequest {
            parent_id: Some(plans.id.clone()),
            append: true,
            ..Default::default()
        });
        let _: PageMeta = call(&b.backend, "PATCH", &format!("/api/pages/{}", garden.id), UpdatePageRequest {
            title: Some("Garden patch".into()),
            ..Default::default()
        });
        b.write(&garden.id, "Tomatoes.");
        assert!(matches!(a.round(), Err(DriveError::Net(_))));
        drive.offline.store(false, Ordering::Relaxed);
        a.round().unwrap();
        b.round().unwrap();
        a.round().unwrap();
        let expected = [("Plans".to_owned(), None), ("Garden patch".to_owned(), Some("Plans".to_owned()))];
        assert_eq!(a.titles(), expected);
        assert_eq!(b.titles(), expected);
        // The rename also rewrote the link on b, and a got that too.
        assert_eq!(a.text(&plans.id), "Grow [[Garden patch]] things.");
        assert_eq!(a.text(&garden.id), "Tomatoes.");

        // A revoked sign-in is reported as such; nothing is lost meanwhile.
        drive.revoked.store(true, Ordering::Relaxed);
        a.write(&garden.id, "Tomatoes and beans.");
        assert_eq!(a.round(), Err(DriveError::SignedOut));
        drive.revoked.store(false, Ordering::Relaxed);
        a.round().unwrap();
        b.round().unwrap();
        assert_eq!(b.text(&garden.id), "Tomatoes and beans.");

        // Deleting the file on b removes a's copy and trashes it in Drive.
        let deleted: DeleteBlobsResponse =
            call(&b.backend, "POST", &format!("/api/admin/orgs/{org}/blobs/delete"), DeleteBlobsRequest { ids: vec![file.id.clone()] });
        assert_eq!(deleted.deleted, 1);
        assert_eq!(b.backend.request("GET", &file.path(), Vec::new()).0, 404);
        b.round().unwrap();
        assert!(drive.trashed(&format!("{}-seed.txt", file.id)));
        a.round().unwrap();
        assert_eq!(a.backend.request("GET", &file.path(), Vec::new()).0, 404);
        let files: Vec<BlobInfo> = call(&a.backend, "GET", &format!("/api/admin/orgs/{org}/blobs"), ());
        assert!(files.is_empty());

        // A page deleted for good on a goes on b too, and both devices'
        // copies of it go to Drive's trash.
        let scratch: PageMeta =
            call(&a.backend, "POST", &format!("/api/orgs/{org}/pages"), CreatePageRequest { title: Some("Scratch".into()), ..Default::default() });
        a.write(&scratch.id, "From a.");
        a.round().unwrap();
        b.round().unwrap();
        b.write(&scratch.id, "From a and b.");
        b.round().unwrap();
        a.round().unwrap();
        let name = format!("{}.loro", scratch.id);
        assert_eq!(drive.copies(&name), (2, 0));
        b.backend.flush();
        assert!(b.root.join(&org).join("pages").join(&name).is_file());
        let _: () = call(&a.backend, "DELETE", &format!("/api/pages/{}", scratch.id), ());
        let _: () = call(&a.backend, "POST", &format!("/api/pages/{}/purge", scratch.id), ());
        a.round().unwrap();
        assert_eq!(drive.copies(&name), (2, 1));
        b.round().unwrap();
        assert_eq!(drive.copies(&name), (2, 2));
        assert_eq!(b.titles(), expected);
        assert!(call::<Trash>(&b.backend, "GET", &format!("/api/orgs/{org}/trash"), ()).pages.is_empty());
        assert!(!b.root.join(&org).join("pages").join(&name).exists());
        a.round().unwrap();

        // A third device, and a restart of the first, catch up from Drive.
        let mut c = Device::new(&drive);
        c.round().unwrap();
        assert_eq!(c.titles(), expected);
        a.engine.save();
        let again = Engine::open(&a.root, drive.clone());
        assert_eq!(again.saved.device, a.engine.saved.device);
        assert_eq!(again.saved.token, a.engine.saved.token);
    }
}
