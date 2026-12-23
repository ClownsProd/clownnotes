//! Exporting an organization as one zip file.
//!
//! The zip serves two purposes at once:
//!
//! - **Readable markdown**: one `.md` file per page in folders that mirror
//!   the page tree, links between pages and to files rewritten as relative
//!   paths, and a page's whiteboard notes written into its file in the order
//!   the connectors give ([`clown_core::export::flatten_page`]).
//! - **An exact copy** under `.clownnotes/`: every page's own note, its
//!   whiteboard as stored, its comments and its settings, for importing back.
//!
//! Both use the `assets/` folder, which holds every file uploaded to the
//! organization, used by a page or not.
//!
//! ```text
//! <Org>/
//!   Roadmap.md
//!   Roadmap/Q1.md
//!   assets/<blob id>-<file name>
//!   .clownnotes/manifest.json
//!   .clownnotes/pages/<page id>.json
//! ```

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::{Path as FsPath, PathBuf};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use clown_core::export::{
    file_stem, flatten_page, front_matter, link_destination, relative_path, rewrite_destinations, sibling_stems,
    utc_fields,
};
use clown_core::links::PAGE_SCHEME;
use clown_core::*;
use serde_json::json;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::AppState;
use crate::auth::Auth;
use crate::error::{AppError, AppResult};
use crate::ops;
use crate::store::{new_id, now_ms};

/// Version of the `.clownnotes/` layout, written to `manifest.json`.
pub const FORMAT: u32 = 1;

/// How long an address from [`ticket`] can start a download.
const TICKET_MS: i64 = 60 * 1000;

/// The top folder inside the zip for files that are not pages.
const ASSETS: &str = "assets";

fn zip_error(e: zip::result::ZipError) -> AppError {
    AppError::Internal(format!("writing the export: {e}"))
}

fn io_error(e: std::io::Error) -> AppError {
    AppError::Internal(format!("writing the export: {e}"))
}

/// Where each page's markdown file goes, relative to the organization's
/// folder: `Roadmap.md`, and `Roadmap/Q1.md` for its sub-page.
pub fn page_paths(pages: &[PageMeta]) -> HashMap<Id, String> {
    let children = tree::children_map(pages);
    let mut paths = HashMap::new();
    let mut folders: Vec<(Option<&str>, String)> = vec![(None, String::new())];
    while let Some((parent, folder)) = folders.pop() {
        let Some(siblings) = children.get(&parent) else { continue };
        let titles: Vec<&str> = siblings.iter().map(|p| p.title.as_str()).collect();
        // The top folder also holds the files and the exact copy.
        let taken: &[&str] = if parent.is_none() { &[ASSETS] } else { &[] };
        for (page, stem) in siblings.iter().zip(sibling_stems(&titles, taken)) {
            let path = format!("{folder}{stem}");
            paths.insert(page.id.clone(), format!("{path}.md"));
            folders.push((Some(page.id.as_str()), format!("{path}/")));
        }
    }
    paths
}

/// Where an uploaded file goes: `assets/<id>-<name>`, with the name made
/// safe the way the file's own address does it.
fn asset_path(blob: &BlobInfo) -> String {
    let address = blob.path();
    let name = address.rsplit('/').next().unwrap_or("file");
    format!("{ASSETS}/{}-{name}", blob.id)
}

/// Files that are compressed already gain nothing from deflating again.
fn compression_for(mime: &str) -> CompressionMethod {
    let packed = ["image/", "video/", "audio/", "application/zip", "application/gzip", "application/pdf"]
        .iter()
        .any(|p| mime.starts_with(p))
        && !mime.starts_with("image/svg")
        && mime != "image/bmp";
    if packed { CompressionMethod::Stored } else { CompressionMethod::Deflated }
}

/// The zip's time stamp for a time in milliseconds; zip times have no zone
/// and are written in UTC.
fn zip_time(ms: i64) -> DateTime {
    let [year, month, day, hour, minute, second] = utc_fields(ms);
    let field = |v: i64| u8::try_from(v).unwrap_or(0);
    DateTime::from_date_and_time(
        u16::try_from(year).unwrap_or(1980),
        field(month),
        field(day),
        field(hour),
        field(minute),
        field(second),
    )
    .unwrap_or_default()
}

/// Writes the organization's export to `out`.
pub fn write_zip(state: &AppState, org: &Org, out: &FsPath) -> AppResult<()> {
    let pages = state.store.pages(&org.id)?;
    let files = state.store.blob_files(&org.id)?;
    let paths = page_paths(&pages);
    let assets: HashMap<&str, String> = files.iter().map(|(blob, _)| (blob.id.as_str(), asset_path(blob))).collect();
    let titles: HashMap<&str, &str> = pages.iter().map(|p| (p.id.as_str(), p.title.as_str())).collect();
    let root = file_stem(&org.name);

    let mut zip = ZipWriter::new(BufWriter::new(File::create(out).map_err(io_error)?));
    let now = now_ms();
    let text_options = |at: i64| {
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated).last_modified_time(zip_time(at))
    };

    // The tree order keeps related files next to each other in the zip.
    let in_order = tree::flatten(&pages, |_| true);
    for row in in_order {
        let meta = row.page;
        let path = &paths[&meta.id];
        let (text, board) = state.hub.read(meta, |doc| (doc.text(), doc.board()))?;

        // Links and files, as paths relative to this page's file.
        let rewrite = |markdown: &str| {
            rewrite_destinations(markdown, |dest| {
                let target = match dest.strip_prefix(PAGE_SCHEME) {
                    Some(id) => paths.get(id.trim())?,
                    None => assets.get(blob_id_of(dest)?)?,
                };
                Some(link_destination(&relative_path(path, target)))
            })
        };
        let card = |node: &BoardNode| match node.kind {
            NodeKind::Text => rewrite(&node.text),
            NodeKind::Page => {
                let id = node.page_id.as_deref().unwrap_or_default();
                match (paths.get(id), titles.get(id)) {
                    (Some(target), Some(&title)) => format!(
                        "[{}]({})",
                        escape_link_text(title),
                        link_destination(&relative_path(path, target))
                    ),
                    _ => "Deleted page".to_owned(),
                }
            }
        };
        let body = flatten_page(&rewrite(&text), &board, &meta.id, card);
        let markdown = format!("{}\n{body}", front_matter(meta));
        zip.start_file(format!("{root}/{path}"), text_options(meta.updated_at)).map_err(zip_error)?;
        zip.write_all(markdown.as_bytes()).map_err(io_error)?;

        let comments = crate::comments::copy_out(state, meta)?;
        let copy = json!({ "meta": meta, "markdown": text, "board": board, "comments": comments, "path": path });
        zip.start_file(format!("{root}/.clownnotes/pages/{}.json", meta.id), text_options(meta.updated_at))
            .map_err(zip_error)?;
        zip.write_all(&serde_json::to_vec_pretty(&copy).unwrap_or_default()).map_err(io_error)?;
    }

    let mut listed = Vec::new();
    for (blob, sha) in &files {
        let source = match File::open(state.blobs.file(sha)) {
            Ok(file) => file,
            Err(e) => {
                // A file whose bytes are gone cannot be exported; the rest can.
                tracing::warn!("export of {}: the file {} is missing: {e}", org.id, blob.id);
                continue;
            }
        };
        let options = SimpleFileOptions::default()
            .compression_method(compression_for(&blob.mime))
            .last_modified_time(zip_time(blob.created_at))
            .large_file(blob.size >= i64::from(u32::MAX));
        let path = &assets[blob.id.as_str()];
        zip.start_file(format!("{root}/{path}"), options).map_err(zip_error)?;
        std::io::copy(&mut std::io::BufReader::new(source), &mut zip).map_err(io_error)?;
        listed.push(json!({ "id": blob.id, "name": blob.name, "mime": blob.mime, "path": path }));
    }

    let manifest = json!({
        "format": FORMAT,
        "org": org.name,
        "exported_at": now,
        "app_version": env!("CARGO_PKG_VERSION"),
        "assets": listed,
    });
    zip.start_file(format!("{root}/.clownnotes/manifest.json"), text_options(now)).map_err(zip_error)?;
    zip.write_all(&serde_json::to_vec_pretty(&manifest).unwrap_or_default()).map_err(io_error)?;
    zip.finish().map_err(zip_error)?.flush().map_err(io_error)?;
    Ok(())
}

/// A page title as the text of a markdown link.
fn escape_link_text(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for c in title.chars() {
        if matches!(c, '[' | ']' | '\\' | '*' | '_' | '`' | '<') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

// ---- HTTP ----

/// Removes a file once dropped: the export is deleted when its download
/// ends, however it ends.
struct Removed(PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Builds the export of `org` and sends it as a download.
async fn send(state: AppState, org: Org) -> AppResult<Response> {
    // `upload-…` files under the files folder are left alone by the sweep.
    let path = state.blobs.dir.join(format!("upload-export-{}", new_id()));
    let removed = Removed(path.clone());
    let task_state = state.clone();
    let task_org = org.clone();
    let task_path = path.clone();
    tokio::task::spawn_blocking(move || write_zip(&task_state, &task_org, &task_path))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))??;

    let file = tokio::fs::File::open(&path).await.map_err(io_error)?;
    let size = file.metadata().await.map_err(io_error)?.len();
    // The stream owns the file and then the guard, so the file is closed
    // before it is removed (which Windows needs).
    let stream = futures_util::stream::unfold((file, removed), |(mut file, removed)| async move {
        use tokio::io::AsyncReadExt as _;
        let mut buf = vec![0; 64 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(Bytes::from(buf)), (file, removed)))
            }
            Err(e) => Some((Err(e), (file, removed))),
        }
    });

    let mut response = Body::from_stream(stream).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(value) = crate::blobs::disposition(false, &format!("{}.zip", file_stem(&org.name))) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// `GET /api/orgs/{org}/export`: the organization as a zip, for any member.
pub async fn export(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<Response> {
    ops::require_org(&state, &auth.user, &org)?;
    let org = state.store.org(&org)?;
    send(state, org).await
}

/// `POST /api/orgs/{org}/export-ticket`: an address that downloads the
/// export without signing in, for a browser, which cannot send the token
/// with a plain link. It works once, within a minute.
pub async fn ticket(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<Json<BlobTicket>> {
    ops::require_org(&state, &auth.user, &org)?;
    let ticket = format!("{}{}", new_id(), new_id());
    let now = now_ms();
    let mut tickets = state.blobs.export_tickets.lock().unwrap_or_else(|p| p.into_inner());
    tickets.retain(|_, (_, expires)| *expires > now);
    tickets.insert(ticket.clone(), (org, now + TICKET_MS));
    Ok(Json(BlobTicket { path: format!("/api/export/{ticket}") }))
}

/// `GET /api/export/{ticket}`: the download a ticket stands for.
pub async fn download(State(state): State<AppState>, Path(ticket): Path<String>) -> AppResult<Response> {
    let org = {
        let mut tickets = state.blobs.export_tickets.lock().unwrap_or_else(|p| p.into_inner());
        tickets.remove(&ticket).filter(|(_, expires)| *expires > now_ms()).map(|(org, _)| org)
    };
    let org = state.store.org(&org.ok_or(AppError::NotFound("download"))?)?;
    send(state, org).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::sync::Arc;

    use clown_core::doc::{BODY_NODE, BoardEdge, Stroke};

    fn state() -> (AppState, PathBuf) {
        let store = Arc::new(crate::store::Store::in_memory().unwrap());
        let dir = std::env::temp_dir().join(format!("clown-export-{}", new_id()));
        let state = AppState {
            hub: Arc::new(crate::hub::Hub::new(store.clone())),
            blobs: Arc::new(crate::blobs::BlobStore::new(dir.clone(), 1 << 20).unwrap()),
            store,
            github: None,
        };
        (state, dir)
    }

    fn node(id: &str, kind: NodeKind, page_id: Option<&str>, text: &str, x: f64, y: f64) -> BoardNode {
        BoardNode {
            id: id.into(),
            kind,
            page_id: page_id.map(Into::into),
            text: text.into(),
            x,
            y,
            w: 300.,
            h: 120.,
            color: Some("yellow".into()),
            scale: 1.5,
        }
    }

    fn read_zip(path: &FsPath) -> HashMap<String, Vec<u8>> {
        let mut archive = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        (0..archive.len())
            .map(|i| {
                let mut entry = archive.by_index(i).unwrap();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                (entry.name().unwrap().to_string(), bytes)
            })
            .collect()
    }

    #[test]
    fn an_organization_exports_as_markdown_files_an_exact_copy_and_assets() {
        let (state, dir) = state();
        let user = state.store.create_user("ann", "", "hash", false).unwrap();
        let org = state.store.create_org("Acme: Docs").unwrap();
        let store = &state.store;

        let png = b"\x89PNG not really".to_vec();
        let sha = state.blobs.put_bytes(&png).unwrap();
        let image = store.add_blob(&org.id, "my shot.png", "image/png", png.len() as i64, &sha, &user.id).unwrap();
        let unused_sha = state.blobs.put_bytes(b"kept anyway").unwrap();
        let unused = store.add_blob(&org.id, "notes.txt", "text/plain", 11, &unused_sha, &user.id).unwrap();

        let roadmap = store.create_page(&org.id, None, "Roadmap", &user.id).unwrap();
        let q1 = store.create_page(&org.id, Some(&roadmap.id), "Q1/Q2", &user.id).unwrap();
        store.create_page(&org.id, None, "Spec", &user.id).unwrap();
        let twin = store.create_page(&org.id, None, "spec", &user.id).unwrap();
        let gone = store.create_page(&org.id, None, "Old", &user.id).unwrap();
        store.trash_page(&gone.id).unwrap();

        let q1_text = format!(
            "Back to [the roadmap](page:{}) or [[Spec]].\n\n![shot]({})\n",
            roadmap.id,
            image.path()
        );
        state.hub.edit(&q1, "ann", |doc| doc.set_text(&q1_text)).unwrap();
        let board = Board {
            nodes: vec![
                node(BODY_NODE, NodeKind::Page, Some(&roadmap.id), "", 0., 0.),
                node("a", NodeKind::Text, None, &format!("Card with ![pic]({})", image.path()), 400., 0.),
                node("b", NodeKind::Page, Some(&q1.id), "", 400., 300.),
                node("c", NodeKind::Page, Some(&gone.id), "", 0., 600.),
                node("d", NodeKind::Text, None, "Loose note", -400., 900.),
            ],
            edges: vec![
                BoardEdge { id: "e1".into(), from: BODY_NODE.into(), to: "a".into(), label: "first".into(), ..Default::default() },
                BoardEdge {
                    id: "e2".into(),
                    from: "a".into(),
                    to: "b".into(),
                    label: String::new(),
                    from_side: "bottom".into(),
                    ..Default::default()
                },
            ],
            strokes: vec![Stroke { id: "s".into(), points: vec![(0., 0.), (5., 5.)], color: String::new(), width: 2. }],
        };
        state
            .hub
            .edit(&roadmap, "ann", |doc| {
                doc.set_text("Roadmap intro")?;
                doc.set_board(&board)
            })
            .unwrap();
        store.set_whiteboard(&roadmap.id, true).unwrap();
        let roadmap = store.page(&roadmap.id).unwrap();

        let out = dir.join("out.zip");
        write_zip(&state, &store.org(&org.id).unwrap(), &out).unwrap();
        let files = read_zip(&out);
        let text = |name: &str| String::from_utf8(files[name].clone()).unwrap_or_else(|_| panic!("{name}"));

        // The tree, safe names, no trashed page.
        let mut names: Vec<&str> = files.keys().map(String::as_str).filter(|n| n.ends_with(".md")).collect();
        names.sort();
        assert_eq!(names, ["Acme- Docs/Roadmap.md", "Acme- Docs/Roadmap/Q1-Q2.md", "Acme- Docs/Spec.md", "Acme- Docs/spec (2).md"]);
        assert!(!files.keys().any(|n| n.contains(&gone.id)));

        // Links relative to the file; wikilinks kept; files into assets.
        let asset = format!("assets/{}-my-shot.png", image.id);
        let q1_md = text("Acme- Docs/Roadmap/Q1-Q2.md");
        assert!(q1_md.starts_with("---\ntitle: \"Q1/Q2\"\ncreated: "), "{q1_md}");
        assert!(q1_md.contains("Back to [the roadmap](../Roadmap.md) or [[Spec]]."), "{q1_md}");
        assert!(q1_md.contains(&format!("![shot](../{asset})")), "{q1_md}");

        // The whiteboard's notes, in connector order, after the page's note.
        let roadmap_md = text("Acme- Docs/Roadmap.md");
        assert!(roadmap_md.starts_with("---\ntitle: \"Roadmap\"\nwhiteboard: true\n"), "{roadmap_md}");
        let body = roadmap_md.split_once("\n---\n\n").unwrap().1;
        assert_eq!(
            body,
            format!(
                "Roadmap intro\n\n---\n\n*first*\n\nCard with ![pic]({asset})\n\n---\n\n\
                 [Q1/Q2](Roadmap/Q1-Q2.md)\n\n---\n\nDeleted page\n\n---\n\nLoose note\n"
            )
        );

        // Every file of the organization, used or not, byte for byte.
        assert_eq!(files[&format!("Acme- Docs/{asset}")], png);
        assert_eq!(files[&format!("Acme- Docs/assets/{}-notes.txt", unused.id)], b"kept anyway");

        // The exact copy equals the live documents.
        let copy: serde_json::Value =
            serde_json::from_slice(&files[&format!("Acme- Docs/.clownnotes/pages/{}.json", roadmap.id)]).unwrap();
        assert_eq!(copy["markdown"], "Roadmap intro");
        assert_eq!(copy["path"], "Roadmap.md");
        assert_eq!(serde_json::from_value::<PageMeta>(copy["meta"].clone()).unwrap(), roadmap);
        let live_board = state.hub.read(&roadmap, |doc| doc.board()).unwrap();
        assert_eq!(serde_json::from_value::<Board>(copy["board"].clone()).unwrap(), live_board);
        assert_eq!(live_board.strokes.len(), 1);
        let q1_copy: serde_json::Value =
            serde_json::from_slice(&files[&format!("Acme- Docs/.clownnotes/pages/{}.json", q1.id)]).unwrap();
        assert_eq!(q1_copy["markdown"], q1_text);
        assert!(files.contains_key(&format!("Acme- Docs/.clownnotes/pages/{}.json", twin.id)));

        let manifest: serde_json::Value = serde_json::from_slice(&files["Acme- Docs/.clownnotes/manifest.json"]).unwrap();
        assert_eq!(manifest["format"], 1);
        assert_eq!(manifest["org"], "Acme: Docs");
        assert_eq!(manifest["assets"].as_array().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn page_paths_follow_the_tree() {
        let page = |id: &str, parent: Option<&str>, title: &str, position: f64| PageMeta {
            id: id.into(),
            org_id: "o".into(),
            parent_id: parent.map(Into::into),
            position,
            title: title.into(),
            icon: None,
            whiteboard: false,
            created_at: 0,
            updated_at: 0,
        };
        let pages = [
            page("a", None, "assets", 1.),
            page("b", Some("a"), "", 1.),
            page("c", Some("a"), "", 2.),
            page("d", Some("c"), "Deep", 1.),
        ];
        let paths = page_paths(&pages);
        assert_eq!(paths["a"], "assets (2).md");
        assert_eq!(paths["b"], "assets (2)/Untitled.md");
        assert_eq!(paths["c"], "assets (2)/Untitled (2).md");
        assert_eq!(paths["d"], "assets (2)/Untitled (2)/Deep.md");
    }
}
