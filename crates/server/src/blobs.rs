//! Uploaded files: images, videos and anything else a note refers to.
//!
//! The bytes are kept on disk under the data directory, named by their
//! SHA-256; the database knows which organization each file belongs to.
//! Reading a file needs the same access as its organization's pages, a
//! short-lived ticket (for handing an address to a browser or a media
//! player), or a public link to a page whose note uses the file.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Mutex;

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::Json;
use clown_core::*;
use futures_util::StreamExt as _;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tower_http::services::ServeFile;

use crate::AppState;
use crate::auth::{Admin, Auth};
use crate::error::{AppError, AppResult};
use crate::ops;
use crate::store::{new_id, now_ms};

/// How long an address from [`ticket`] opens its file.
const TICKET_MS: i64 = 6 * 3600 * 1000;

/// Where files live and the tickets handed out for them.
pub struct BlobStore {
    pub dir: PathBuf,
    /// Largest upload accepted, in bytes.
    pub max_bytes: u64,
    tickets: Mutex<HashMap<String, (Id, i64)>>,
    /// Tickets for downloading an organization's export: organization id
    /// and when the ticket expires. See [`crate::export`].
    pub(crate) export_tickets: Mutex<HashMap<String, (Id, i64)>>,
}

impl BlobStore {
    pub fn new(dir: PathBuf, max_bytes: u64) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            max_bytes,
            tickets: Mutex::new(HashMap::new()),
            export_tickets: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn file(&self, sha: &str) -> PathBuf {
        self.dir.join(sha)
    }

    /// Removes the bytes of a file nothing refers to any more.
    pub fn forget(&self, sha: Option<String>) {
        if let Some(sha) = sha
            && let Err(e) = std::fs::remove_file(self.file(&sha))
        {
            tracing::warn!("could not remove the file {sha}: {e}");
        }
    }

    /// Deletes files on disk that no row refers to: what is left behind when
    /// an organization is deleted, or an upload was cut off.
    pub fn sweep(&self, store: &crate::store::Store) {
        let Ok(known) = store.blob_hashes() else { return };
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // `upload-…` files are uploads still being received.
            if !known.contains(&name) && !name.starts_with("upload-") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Streams `body` to disk. Returns the SHA-256 of what was written and its size.
    pub async fn receive(&self, body: Body) -> AppResult<(String, u64)> {
        let temp = self.dir.join(format!("upload-{}", new_id()));
        let outcome = self.write(body, &temp).await;
        match outcome {
            Ok((sha, size)) => {
                let target = self.file(&sha);
                if target.exists() {
                    let _ = tokio::fs::remove_file(&temp).await;
                } else {
                    tokio::fs::rename(&temp, &target).await.map_err(io_error)?;
                }
                Ok((sha, size))
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&temp).await;
                Err(e)
            }
        }
    }

    pub async fn write(&self, body: Body, path: &FsPath) -> AppResult<(String, u64)> {
        let mut file = tokio::fs::File::create(path).await.map_err(io_error)?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| AppError::bad(format!("the upload was interrupted: {e}")))?;
            size += chunk.len() as u64;
            if size > self.max_bytes {
                return Err(AppError::bad(format!(
                    "the file is larger than the {} MB this server accepts",
                    self.max_bytes / (1024 * 1024)
                )));
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(io_error)?;
        }
        file.flush().await.map_err(io_error)?;
        let sha: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        Ok((sha, size))
    }

    /// Writes bytes already in memory, as [`BlobStore::receive`] would.
    pub fn put_bytes(&self, bytes: &[u8]) -> AppResult<String> {
        let sha: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        let target = self.file(&sha);
        if !target.exists() {
            let temp = self.dir.join(format!("upload-{}", new_id()));
            std::fs::write(&temp, bytes).map_err(io_error)?;
            std::fs::rename(&temp, &target).map_err(io_error)?;
        }
        Ok(sha)
    }

    fn new_ticket(&self, blob_id: &str) -> String {
        let ticket = format!("{}{}", new_id(), new_id());
        let now = now_ms();
        let mut tickets = self.tickets.lock().unwrap_or_else(|p| p.into_inner());
        tickets.retain(|_, (_, expires)| *expires > now);
        tickets.insert(ticket.clone(), (blob_id.to_owned(), now + TICKET_MS));
        ticket
    }

    fn ticket_opens(&self, ticket: &str, blob_id: &str) -> bool {
        let tickets = self.tickets.lock().unwrap_or_else(|p| p.into_inner());
        tickets.get(ticket).is_some_and(|(id, expires)| id == blob_id && *expires > now_ms())
    }
}

fn io_error(e: std::io::Error) -> AppError {
    AppError::Internal(format!("file storage: {e}"))
}

/// The media type of a file from its name, for uploads that do not say.
pub fn guess_mime(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "txt" | "md" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control() && !matches!(c, '/' | '\\')).collect();
    let name = name.trim();
    if name.is_empty() { "file".to_owned() } else { name.chars().take(200).collect() }
}

// ---- Handlers ----

#[derive(Deserialize)]
pub struct UploadQuery {
    name: Option<String>,
}

/// `POST /api/orgs/{org}/blobs?name=…` with the file as the request body.
pub async fn upload(
    State(state): State<AppState>,
    auth: Auth,
    Path(org): Path<Id>,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Json<BlobInfo>> {
    ops::require_org(&state, &auth.user, &org)?;
    let name = clean_name(query.name.as_deref().unwrap_or(""));
    let declared = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    let mime = if declared.is_empty() || declared == "application/octet-stream" {
        guess_mime(&name).to_owned()
    } else {
        declared.to_owned()
    };
    let (sha, size) = state.blobs.receive(body).await?;
    let info = state.store.add_blob(&org, &name, &mime, size as i64, &sha, &auth.user.id)?;
    Ok(Json(info))
}

#[derive(Deserialize)]
pub struct ServeQuery {
    ticket: Option<String>,
}

/// `GET /api/blobs/{id}[/{name}]`: for members of the file's organization,
/// or with a ticket.
pub async fn serve(
    State(state): State<AppState>,
    Path(params): Path<Vec<(String, String)>>,
    Query(query): Query<ServeQuery>,
    request: Request,
) -> Response {
    let Some(id) = params.into_iter().find(|(k, _)| k == "id").map(|(_, v)| v) else {
        return AppError::NotFound("file").into_response();
    };
    let allowed = match &query.ticket {
        Some(ticket) => {
            if state.blobs.ticket_opens(ticket, &id) {
                Ok(())
            } else {
                Err(AppError::Forbidden)
            }
        }
        None => member_of_blob(&state, request.headers(), &id),
    };
    match allowed {
        Ok(()) => send(&state, &id, request).await,
        Err(e) => e.into_response(),
    }
}

fn member_of_blob(state: &AppState, headers: &HeaderMap, id: &str) -> AppResult<()> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or(AppError::Unauthorized)?;
    let session = state.store.authenticate(token)?;
    let (info, _) = state.store.blob(id)?;
    ops::require_org(state, &session.user, &info.org_id)
}

/// `GET /api/public/{token}/blobs/{id}[/{name}]`: a file used by a page that
/// a public link shows, or any file of a published organization.
pub async fn serve_public(
    State(state): State<AppState>,
    Path(params): Path<Vec<(String, String)>>,
    request: Request,
) -> Response {
    let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default();
    let (token, id) = (get("token"), get("id"));
    let allowed = public_file_allowed(&state, &token, &id);
    match allowed {
        Ok(()) => send(&state, &id, request).await,
        Err(e) => e.into_response(),
    }
}

/// Whether the public link `token` may show the file `id`.
fn public_file_allowed(state: &AppState, token: &str, id: &str) -> AppResult<()> {
    let (info, _) = state.store.blob(id)?;
    let shown = match state.store.share_scope(token)? {
        crate::store::ShareScope::Page(root) => info.org_id == root.org_id && state.store.blob_in_subtree(&root.id, id)?,
        // A published organization shows all of its files.
        crate::store::ShareScope::Org(org) => info.org_id == org.id,
    };
    if shown { Ok(()) } else { Err(AppError::NotFound("file")) }
}

/// Sends a file's bytes, answering range requests so videos can seek.
async fn send(state: &AppState, id: &str, request: Request) -> Response {
    let (info, sha) = match state.store.blob(id) {
        Ok(found) => found,
        Err(e) => return e.into_response(),
    };
    let mime = HeaderValue::from_str(&info.mime).unwrap_or(HeaderValue::from_static("application/octet-stream"));
    // The bytes are stored without an extension; the type is set below.
    let mut service = ServeFile::new(state.blobs.file(&sha));
    let (parts, _) = request.into_parts();
    let request = Request::from_parts(parts, Body::empty());
    match service.try_call(request).await {
        Ok(response) => {
            let mut response = response.map(Body::new);
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_TYPE, mime);
            // A file never changes: its id names exactly these bytes.
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=31536000, immutable"));
            headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            // Shown in the browser where it can be (images, video, PDF);
            // anything that could run script there is downloaded instead.
            let inline = ["image/", "video/", "audio/", "application/pdf", "text/plain"]
                .iter()
                .any(|prefix| info.mime.starts_with(prefix))
                && !info.mime.starts_with("image/svg");
            if let Some(value) = disposition(inline, &info.name) {
                headers.insert(header::CONTENT_DISPOSITION, value);
            }
            response
        }
        Err(e) => AppError::Internal(format!("file storage: {e}")).into_response(),
    }
}

/// A `Content-Disposition` header naming the file `name`, shown in the
/// browser when `inline`, otherwise downloaded.
pub(crate) fn disposition(inline: bool, name: &str) -> Option<HeaderValue> {
    let filename: String = name.chars().map(|c| if c == '"' || c.is_control() { '_' } else { c }).collect();
    let encoded: String = filename
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    let ascii: String = filename.chars().map(|c| if c.is_ascii() { c } else { '_' }).collect();
    let value = format!(
        "{}; filename=\"{ascii}\"; filename*=UTF-8''{encoded}",
        if inline { "inline" } else { "attachment" }
    );
    HeaderValue::from_str(&value).ok()
}

/// `POST /api/blobs/{id}/ticket`: an address that opens the file for a few
/// hours without signing in, for a browser tab or a media player.
pub async fn ticket(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<BlobTicket>> {
    let (info, _) = state.store.blob(&id)?;
    ops::require_org(&state, &auth.user, &info.org_id)?;
    let ticket = state.blobs.new_ticket(&id);
    Ok(Json(BlobTicket { path: format!("{}?ticket={ticket}", info.path()) }))
}

// ---- Administration ----

pub async fn storage(State(state): State<AppState>, _: Admin) -> AppResult<Json<Vec<OrgStorage>>> {
    Ok(Json(state.store.storage()?))
}

pub async fn list(State(state): State<AppState>, _: Admin, Path(org): Path<Id>) -> AppResult<Json<Vec<BlobInfo>>> {
    Ok(Json(state.store.blobs(&org)?))
}

pub async fn delete(State(state): State<AppState>, _: Admin, Path(id): Path<Id>) -> AppResult<()> {
    let unused = state.store.delete_blob(&id)?;
    state.blobs.forget(unused);
    Ok(())
}

/// `POST /api/admin/orgs/{org}/blobs/delete`: deletes several of the
/// organization's files. Ids of other organizations' files, or of files
/// already gone, are skipped.
pub async fn delete_many(
    State(state): State<AppState>,
    _: Admin,
    Path(org): Path<Id>,
    Json(request): Json<DeleteBlobsRequest>,
) -> AppResult<Json<DeleteBlobsResponse>> {
    let mut deleted = 0;
    for id in &request.ids {
        match state.store.blob(id) {
            Ok((info, _)) if info.org_id == org => {
                state.blobs.forget(state.store.delete_blob(id)?);
                deleted += 1;
            }
            Ok(_) | Err(AppError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Json(DeleteBlobsResponse { deleted }))
}

// ---- Import ----

#[derive(Deserialize)]
pub struct ImportQuery {
    /// An existing organization to add the pages to.
    org: Option<Id>,
    /// Or the name of a new one; the name the file suggests when both are
    /// left out.
    name: Option<String>,
    /// The uploaded file's name, which names a single markdown file's page.
    file: Option<String>,
}

/// `POST /api/admin/import?org=…|name=…&file=…` with the file as the body:
/// anything [`crate::import_md::read`] accepts.
pub async fn import(
    State(state): State<AppState>,
    Admin(admin): Admin,
    Query(query): Query<ImportQuery>,
    body: Body,
) -> AppResult<Json<ImportReport>> {
    let path = crate::import_md::receive(&state, body).await?;
    let task_state = state.clone();
    let task_path = path.clone();
    let outcome = tokio::task::spawn_blocking(move || -> AppResult<ImportReport> {
        let state = task_state;
        // Read first, so that a wrong file leaves no empty organization behind.
        let import = crate::import_md::read(&task_path, query.file.as_deref(), crate::import_md::unpack_limit(&state))?;
        let org = match query.org.filter(|o| !o.is_empty()) {
            Some(id) => state
                .store
                .orgs_for(&admin)?
                .into_iter()
                .find(|o| o.id == id)
                .ok_or(AppError::NotFound("organization"))?,
            None => {
                let name = query
                    .name
                    .map(|n| n.trim().to_owned())
                    .filter(|n| !n.is_empty())
                    .or_else(|| import.name())
                    .unwrap_or_else(|| "Imported".to_owned());
                let org = state.store.create_org(&name)?;
                // The administrator who imported it can see it anyway; making
                // them its owner lists them among its members.
                state.store.add_member(&org.id, &admin.id, "owner")?;
                org
            }
        };
        crate::import_md::run(&state, &admin, import, &org, None)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()));
    let _ = tokio::fs::remove_file(&path).await;
    Ok(Json(outcome??))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn a_published_organization_shows_its_files_and_nobody_else_s() {
        let store = Arc::new(crate::store::Store::in_memory().unwrap());
        let dir = std::env::temp_dir().join(format!("clown-blobs-{}", new_id()));
        let state = AppState {
            hub: Arc::new(crate::hub::Hub::new(store.clone())),
            blobs: Arc::new(BlobStore::new(dir.clone(), 1 << 20).unwrap()),
            store,
            github: None,
        };
        let user = state.store.create_user("ann", "", "hash", true).unwrap();
        let (ours, theirs) = (state.store.create_org("Ours").unwrap(), state.store.create_org("Theirs").unwrap());
        let sha = state.blobs.put_bytes(b"x").unwrap();
        let unused = state.store.add_blob(&ours.id, "a.png", "image/png", 1, &sha, &user.id).unwrap();
        let other = state.store.add_blob(&theirs.id, "b.png", "image/png", 1, &sha, &user.id).unwrap();
        let token = state.store.create_org_share(&ours.id, &user.id).unwrap();
        assert!(public_file_allowed(&state, &token, &unused.id).is_ok());
        assert!(public_file_allowed(&state, &token, &other.id).is_err());
        // A page link still needs the file to be used below its page.
        let page = state.store.create_page(&ours.id, None, "P", &user.id).unwrap();
        let page_token = state.store.create_share(&page.id, &user.id).unwrap();
        assert!(public_file_allowed(&state, &page_token, &unused.id).is_err());
        state.store.delete_org_share(&ours.id).unwrap();
        assert!(public_file_allowed(&state, &token, &unused.id).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
