//! Importing anything ClownNotes can read: the format is found from the file.
//!
//! - **Our own export** (a zip with `.clownnotes/manifest.json`, see
//!   [`crate::export`]): restored from its exact copy, every page with its
//!   note, whiteboard, settings and files as they were. The markdown files
//!   beside it are not read.
//! - **AFFiNE**: a workspace backup or a snapshot archive, see
//!   [`crate::import`].
//! - **Plain markdown**: an Obsidian vault, a Notion "Markdown & CSV"
//!   export, any zip of `.md` files, or one markdown file. Folders become
//!   parent pages, relative links become page links, and pictures and other
//!   files become uploaded files.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read as _;
use std::path::{Path as FsPath, PathBuf};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use clown_core::doc::BODY_NODE;
use clown_core::export::rewrite_destinations;
use clown_core::links::{LinkTarget, PAGE_SCHEME, normalize_title, parse_links};
use clown_core::proto::ServerMsg;
use clown_core::*;
use serde::Deserialize;
use serde_json::Value;

use crate::AppState;
use crate::auth::Auth;
use crate::comments::CopiedThread;
use crate::error::{AppError, AppResult};
use crate::ops;
use crate::store::new_id;

/// What an uploaded file turned out to be, read and ready to import.
pub enum Import {
    Affine(crate::import::Workspace),
    Exact(ExactCopy),
    Markdown(Markdown),
}

impl Import {
    /// A name for a new organization made for the import, when the file
    /// suggests one.
    pub fn name(&self) -> Option<String> {
        match self {
            Import::Affine(workspace) => workspace.name.clone(),
            Import::Exact(copy) => copy.org.clone(),
            Import::Markdown(markdown) => markdown.name.clone(),
        }
    }
}

/// Every format accepted, for the error when a file is none of them.
const FORMATS: &str = "expected a ClownNotes export (.zip), an AFFiNE workspace backup (.affine) or snapshot \
     archive (.zip), a zip of markdown files (from Obsidian, Notion or anywhere else) or one markdown file (.md)";

/// Reads the file at `path`. `file_name` is the name it had on the
/// uploader's computer, if known: a single markdown file's page is named
/// after it. `max_bytes` caps what a zip may unpack to.
pub fn read(path: &FsPath, file_name: Option<&str>, max_bytes: u64) -> AppResult<Import> {
    let mut head = [0u8; 16];
    let n = File::open(path).and_then(|mut f| f.read(&mut head)).map_err(io_error)?;
    if n >= 15 && &head[..15] == b"SQLite format 3" {
        return crate::import::read_sqlite(path).map(Import::Affine);
    }
    if n >= 4 && &head[..4] == b"PK\x03\x04" {
        let archive = Archive::open(path, max_bytes)?;
        let manifest = archive
            .paths()
            .find(|p| p.ends_with("/.clownnotes/manifest.json") || *p == ".clownnotes/manifest.json")
            .map(|p| p.strip_suffix(".clownnotes/manifest.json").unwrap_or_default().to_owned());
        if let Some(root) = manifest {
            return ExactCopy::read(archive, &root).map(Import::Exact);
        }
        if archive.paths().any(|p| p.ends_with(".snapshot.json")) {
            return crate::import::read_zip(path).map(Import::Affine);
        }
        if archive.paths().any(is_markdown) {
            return Markdown::from_zip(archive).map(Import::Markdown);
        }
        return Err(AppError::bad(format!("the archive holds nothing to import: {FORMATS}")));
    }
    let bytes = std::fs::read(path).map_err(io_error)?;
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(Import::Markdown(Markdown::single(file_name, text))),
        _ => Err(AppError::bad(format!("this file cannot be imported: {FORMATS}"))),
    }
}

/// Brings what [`read`] found into `org`, as `user`: at the top level, or
/// under the page `under`.
pub fn run(state: &AppState, user: &User, import: Import, org: &Org, under: Option<&str>) -> AppResult<ImportReport> {
    let mut report = match import {
        Import::Affine(workspace) => return crate::import::run(state, user, workspace, org, under),
        Import::Exact(copy) => copy.run(state, user, org, under)?,
        Import::Markdown(markdown) => markdown.run(state, user, org, under)?,
    };
    state.hub.notify(&org.id, ServerMsg::TreeChanged { org: org.id.clone() });
    report.org = Some(org.clone());
    report.warnings.dedup();
    Ok(report)
}

fn io_error(e: std::io::Error) -> AppError {
    AppError::Internal(format!("reading the import: {e}"))
}

fn is_markdown(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

// ---- Zip archives ----

/// A zip archive, with the paths of its files made safe.
struct Archive {
    zip: zip::ZipArchive<File>,
    /// Path inside the archive (folders joined with `/`, nothing climbing
    /// out with `..`), index in the zip and uncompressed size.
    files: Vec<(String, usize, u64)>,
    /// Entries left out because their path was unsafe.
    skipped: usize,
}

impl Archive {
    fn open(path: &FsPath, max_bytes: u64) -> AppResult<Self> {
        let file = File::open(path).map_err(io_error)?;
        let mut zip =
            zip::ZipArchive::new(file).map_err(|e| AppError::bad(format!("the archive could not be read: {e}")))?;
        let mut files = Vec::new();
        let mut skipped = 0;
        let mut total = 0u64;
        for index in 0..zip.len() {
            let Ok(entry) = zip.by_index_raw(index) else { continue };
            if entry.is_dir() {
                continue;
            }
            let Some(name) = entry.name().ok().and_then(|n| safe_path(&n)) else {
                skipped += 1;
                continue;
            };
            total = total.saturating_add(entry.size());
            files.push((name, index, entry.size()));
        }
        // A small zip can unpack to far more than it weighs.
        if total > max_bytes {
            return Err(AppError::bad(format!(
                "the archive unpacks to more than the {} MB this server takes for an import",
                max_bytes / (1024 * 1024)
            )));
        }
        Ok(Self { zip, files, skipped })
    }

    fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|(path, _, _)| path.as_str())
    }

    /// The bytes of the file at `index` in the zip, no more than it claims
    /// to hold.
    fn bytes(&mut self, index: usize, size: u64) -> Option<Vec<u8>> {
        let entry = self.zip.by_index(index).ok()?;
        let mut bytes = Vec::with_capacity(size.min(64 << 20) as usize);
        entry.take(size + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 == size).then_some(bytes)
    }

    fn bytes_of(&mut self, path: &str) -> Option<Vec<u8>> {
        let (_, index, size) = *self.files.iter().find(|(p, _, _)| p == path)?;
        self.bytes(index, size)
    }
}

/// A zip entry's name as a path inside the archive, or `None` when it is
/// absolute or climbs out with `..`. Backslashes count as separators, as
/// some Windows tools write them.
fn safe_path(name: &str) -> Option<String> {
    let name = name.replace('\\', "/");
    if name.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            p if p.contains(':') && parts.is_empty() && p.len() == 2 => return None,
            p => parts.push(p),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

// ---- Our own export: the exact copy ----

/// A page as `.clownnotes/pages/<id>.json` holds it.
#[derive(Deserialize)]
struct CopiedPage {
    meta: PageMeta,
    #[serde(default)]
    markdown: String,
    #[serde(default)]
    board: Board,
    #[serde(default)]
    comments: Vec<CopiedThread>,
}

/// A file of the export, from the manifest.
#[derive(Deserialize)]
struct CopiedFile {
    id: Id,
    name: String,
    #[serde(default)]
    mime: String,
    path: String,
}

pub struct ExactCopy {
    archive: Archive,
    /// Where the export's folder starts inside the zip, e.g. `Acme/`.
    root: String,
    org: Option<String>,
    pages: Vec<CopiedPage>,
    files: Vec<CopiedFile>,
    warnings: Vec<String>,
}

impl ExactCopy {
    fn read(mut archive: Archive, root: &str) -> AppResult<Self> {
        let manifest: Value = archive
            .bytes_of(&format!("{root}.clownnotes/manifest.json"))
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| AppError::bad("the export's manifest.json could not be read"))?;
        let format = manifest.get("format").and_then(Value::as_u64).unwrap_or(0);
        if format > u64::from(crate::export::FORMAT) || format == 0 {
            return Err(AppError::bad(format!(
                "this export is in format {format}, which this server does not know (it reads format {}); \
                 a newer ClownNotes server can import it",
                crate::export::FORMAT
            )));
        }
        let mut warnings = Vec::new();
        let pages_dir = format!("{root}.clownnotes/pages/");
        let page_files: Vec<(String, usize, u64)> = archive
            .files
            .iter()
            .filter(|(p, _, _)| p.starts_with(&pages_dir) && p.ends_with(".json"))
            .cloned()
            .collect();
        let mut pages = Vec::new();
        for (path, index, size) in page_files {
            match archive.bytes(index, size).and_then(|b| serde_json::from_slice::<CopiedPage>(&b).ok()) {
                Some(page) => pages.push(page),
                None => warnings.push(format!("{path} could not be read")),
            }
        }
        let mut files: Vec<CopiedFile> = manifest
            .get("assets")
            .and_then(|a| serde_json::from_value(a.clone()).ok())
            .unwrap_or_default();
        if files.is_empty() {
            // Without a list, the names say it: `assets/<id>-<name>`.
            let assets = format!("{root}assets/");
            files = archive
                .paths()
                .filter_map(|p| p.strip_prefix(&assets))
                .filter_map(|rest| rest.split_once('-'))
                .map(|(id, name)| CopiedFile {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    mime: String::new(),
                    path: format!("assets/{id}-{name}"),
                })
                .collect();
        }
        if archive.skipped > 0 {
            warnings.push(format!("{} entries with unsafe paths were left out", archive.skipped));
        }
        let org = manifest.get("org").and_then(Value::as_str).map(str::to_owned);
        Ok(Self { archive, root: root.to_owned(), org, pages, files, warnings })
    }

    fn run(mut self, state: &AppState, user: &User, org: &Org, under: Option<&str>) -> AppResult<ImportReport> {
        let mut report = ImportReport { warnings: std::mem::take(&mut self.warnings), ..Default::default() };

        // Files first, so that notes can point at their new addresses.
        let mut blobs: HashMap<Id, String> = HashMap::new();
        for file in &self.files {
            let Some(bytes) = self.archive.bytes_of(&format!("{}{}", self.root, file.path)) else {
                report.warnings.push(format!("the file {} is missing from the export", file.name));
                continue;
            };
            let mime = if file.mime.is_empty() { crate::blobs::guess_mime(&file.name).to_owned() } else { file.mime.clone() };
            let sha = state.blobs.put_bytes(&bytes)?;
            let info = state.store.add_blob(&org.id, &file.name, &mime, bytes.len() as i64, &sha, &user.id)?;
            blobs.insert(file.id.clone(), info.path());
            report.files += 1;
        }

        // Pages, parents first, siblings in their order.
        let metas: Vec<PageMeta> = self.pages.iter().map(|p| p.meta.clone()).collect();
        let mut pages: HashMap<Id, PageMeta> = HashMap::new();
        for row in tree::flatten(&metas, |_| true) {
            let old = row.page;
            if pages.contains_key(&old.id) {
                continue;
            }
            let parent = match old.parent_id.as_deref().and_then(|p| pages.get(p)) {
                Some(parent) => Some(parent.id.as_str()),
                None => under,
            };
            let page = state.store.create_page(&org.id, parent, &old.title, &user.id)?;
            if let Some(icon) = old.icon.as_deref().filter(|i| !i.is_empty()) {
                state.store.set_icon(&page.id, Some(icon))?;
            }
            if old.whiteboard {
                state.store.set_whiteboard(&page.id, true)?;
            }
            pages.insert(old.id.clone(), state.store.page(&page.id)?);
            report.pages += 1;
        }

        let rewrite = |text: &str| {
            rewrite_destinations(text, |dest| match dest.strip_prefix(PAGE_SCHEME) {
                Some(id) => pages.get(id.trim()).map(|p| format!("{PAGE_SCHEME}{}", p.id)),
                None => blobs.get(blob_id_of(dest)?).cloned(),
            })
        };
        for copied in &mut self.pages {
            let page = &pages[&copied.meta.id];
            let text = rewrite(&copied.markdown);
            let mut board = copied.board.clone();
            for node in &mut board.nodes {
                match node.kind {
                    NodeKind::Text => node.text = rewrite(&node.text),
                    NodeKind::Page => match node.page_id.as_deref().and_then(|id| pages.get(id)) {
                        Some(target) => node.page_id = Some(target.id.clone()),
                        None if node.id == BODY_NODE => node.page_id = Some(page.id.clone()),
                        None => {
                            node.kind = NodeKind::Text;
                            node.page_id = None;
                            node.text = "Missing page".to_owned();
                            report.warnings.push(format!(
                                "On the whiteboard of “{}”, a card for a page that is not in the export became a note",
                                page.title
                            ));
                        }
                    },
                }
            }
            if !text.trim().is_empty() || !board.nodes.is_empty() || !board.strokes.is_empty() {
                state.hub.fill(page, &user.id, |doc| {
                    doc.set_text(&text)?;
                    doc.set_board(&board)
                })?;
            }
            crate::comments::copy_in(state, user, page, std::mem::take(&mut copied.comments), rewrite)?;
        }
        Ok(report)
    }
}

// ---- Plain markdown ----

/// A markdown file of the archive.
struct MdFile {
    /// Its path inside the archive without the extension, e.g. `Notes/Plan`.
    key: String,
    text: String,
}

pub struct Markdown {
    archive: Option<Archive>,
    /// The folder every path starts with, which was unwrapped (`Vault/`).
    root: String,
    docs: Vec<MdFile>,
    name: Option<String>,
    warnings: Vec<String>,
}

/// Names Notion gives files and folders end in a space and 32 hex digits.
fn strip_notion_id(name: &str) -> &str {
    match name.rsplit_once(' ') {
        Some((title, id)) if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) && !title.trim().is_empty() => {
            title
        }
        _ => name,
    }
}

/// The last part of a path.
fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn parent_of(key: &str) -> Option<&str> {
    key.rsplit_once('/').map(|(parent, _)| parent)
}

/// Skipped wherever they are: an editor's settings, macOS's resource forks
/// and hidden files.
fn hidden(path: &str) -> bool {
    path.split('/').any(|part| part.starts_with('.') || part == "__MACOSX")
}

impl Markdown {
    fn single(file_name: Option<&str>, text: String) -> Self {
        let stem = file_name
            .map(|n| base_name(&n.replace('\\', "/")).to_owned())
            .map(|n| n.rsplit_once('.').map_or(n.clone(), |(stem, _)| stem.to_owned()))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "Imported note".to_owned());
        Self {
            archive: None,
            root: String::new(),
            docs: vec![MdFile { key: stem, text }],
            name: None,
            warnings: Vec::new(),
        }
    }

    fn from_zip(mut archive: Archive) -> AppResult<Self> {
        let mut warnings = Vec::new();
        if archive.skipped > 0 {
            warnings.push(format!("{} entries with unsafe paths were left out", archive.skipped));
        }
        archive.files.retain(|(path, _, _)| !hidden(path));
        // One folder wrapping everything is not a page of its own.
        let mut root = String::new();
        loop {
            let mut firsts = archive.paths().map(|p| p[root.len()..].split_once('/').map(|(first, _)| first));
            let Some(Some(first)) = firsts.next() else { break };
            let first = first.to_owned();
            if !firsts.all(|f| f == Some(first.as_str())) {
                break;
            }
            root = format!("{root}{first}/");
        }
        let name = root.trim_end_matches('/').rsplit('/').next().map(|n| strip_notion_id(n).to_owned()).filter(|n| !n.is_empty());

        let md: Vec<(String, usize, u64)> = archive.files.iter().filter(|(p, _, _)| is_markdown(p)).cloned().collect();
        let mut docs = Vec::new();
        for (path, index, size) in md {
            let Some(bytes) = archive.bytes(index, size) else {
                warnings.push(format!("{path} could not be read"));
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                warnings.push(format!("{path} is not UTF-8 text and was left out"));
                continue;
            };
            let relative = &path[root.len()..];
            let key = relative.rsplit_once('.').map_or(relative, |(stem, _)| stem).to_owned();
            docs.push(MdFile { key, text });
        }
        if docs.is_empty() {
            return Err(AppError::bad(format!("no markdown file in the archive could be read: {FORMATS}")));
        }
        Ok(Self { archive: Some(archive), root, docs, name, warnings })
    }

    fn run(mut self, state: &AppState, user: &User, org: &Org, under: Option<&str>) -> AppResult<ImportReport> {
        let mut report = ImportReport { warnings: std::mem::take(&mut self.warnings), ..Default::default() };

        // Every page: a markdown file, or a folder holding markdown files
        // that has no file of its own name beside it.
        let docs: HashMap<&str, &MdFile> = self.docs.iter().map(|d| (d.key.as_str(), d)).collect();
        let mut keys: HashSet<&str> = docs.keys().copied().collect();
        for doc in &self.docs {
            let mut key = doc.key.as_str();
            while let Some(parent) = parent_of(key) {
                keys.insert(parent);
                key = parent;
            }
        }
        let parsed: HashMap<&str, Parsed> = keys
            .iter()
            .map(|&key| {
                let stem = strip_notion_id(base_name(key));
                let parsed = match docs.get(key) {
                    Some(doc) => parse(stem, &doc.text),
                    None => Parsed { title: stem.to_owned(), ..Default::default() },
                };
                (key, parsed)
            })
            .collect();
        if parsed.values().any(|p| p.from_clownnotes) {
            report.warnings.push(
                "this looks like a ClownNotes export without its .clownnotes folder: no exact copy found, so \
                 whiteboards were imported as text"
                    .to_owned(),
            );
        }

        // Parents first; siblings by name.
        let mut ordered: Vec<&str> = keys.iter().copied().collect();
        ordered.sort_by(|a, b| {
            let depth = |k: &str| k.matches('/').count();
            depth(a).cmp(&depth(b)).then_with(|| {
                strip_notion_id(base_name(a)).to_lowercase().cmp(&strip_notion_id(base_name(b)).to_lowercase())
            })
        });
        let mut pages: HashMap<&str, PageMeta> = HashMap::new();
        for key in &ordered {
            let meta = &parsed[key];
            let parent = match parent_of(key) {
                Some(parent) => pages.get(parent).map(|p| p.id.clone()),
                None => under.map(str::to_owned),
            };
            let page = state.store.create_page(&org.id, parent.as_deref(), &meta.title, &user.id)?;
            if let Some(icon) = &meta.icon {
                state.store.set_icon(&page.id, Some(icon))?;
            }
            if meta.whiteboard {
                state.store.set_whiteboard(&page.id, true)?;
            }
            pages.insert(*key, page);
            report.pages += 1;
        }

        let mut links = Links {
            archive: self.archive.as_mut(),
            root: &self.root,
            pages: &pages,
            by_name: HashMap::new(),
            files_by_name: HashMap::new(),
            uploaded: HashMap::new(),
            state,
            user,
            org,
            files: 0,
        };
        for key in pages.keys() {
            links.by_name.entry(strip_notion_id(base_name(key)).to_lowercase()).or_insert(*key);
        }
        let file_paths: Vec<String> = links.archive.as_ref().map(|a| a.paths().map(str::to_owned).collect()).unwrap_or_default();
        for path in &file_paths {
            let relative = path[self.root.len().min(path.len())..].to_owned();
            if !is_markdown(&relative) {
                links.files_by_name.entry(base_name(&relative).to_lowercase()).or_insert(relative);
            }
        }

        for key in &ordered {
            let Some(body) = parsed[key].body.as_deref() else { continue };
            let page = &pages[key];
            let text = links.rewrite(key, &page.title, body, &mut report.warnings);
            if !text.trim().is_empty() {
                state.hub.fill(page, &user.id, |doc| doc.set_text(&text).map(|_| ()))?;
            }
        }
        report.files = links.files;
        Ok(report)
    }
}

/// A markdown file's title, settings and body.
#[derive(Default)]
struct Parsed {
    title: String,
    icon: Option<String>,
    whiteboard: bool,
    /// `None` for a folder without a file of its own.
    body: Option<String>,
    /// The front matter is the one ClownNotes' export writes.
    from_clownnotes: bool,
}

/// Reads a file's front matter and title. The title is the front matter's
/// `title`, else a leading `# Heading` equal to the file's name (Notion
/// writes one; it is taken out of the body), else the file's name.
fn parse(stem: &str, text: &str) -> Parsed {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (front, body) = front_matter(text);
    let mut parsed = Parsed { title: stem.to_owned(), ..Default::default() };
    // The export leaves a blank line after the front matter.
    let mut body = body.trim_start_matches(['\n', '\r']).to_owned();
    match front.get("title").filter(|t| !t.trim().is_empty()) {
        Some(title) => parsed.title = title.clone(),
        None => {
            let trimmed = body.trim_start_matches(['\n', '\r']);
            let first = trimmed.lines().next().unwrap_or("");
            if let Some(heading) = first.strip_prefix("# ")
                && normalize_title(heading) == normalize_title(stem)
            {
                parsed.title = heading.trim().to_owned();
                body = trimmed[first.len()..].trim_start_matches(['\n', '\r']).to_owned();
            }
        }
    }
    parsed.icon = front.get("icon").filter(|i| !i.trim().is_empty()).cloned();
    parsed.whiteboard = front.get("whiteboard").is_some_and(|w| w == "true");
    parsed.from_clownnotes = ["title", "created", "updated"].iter().all(|k| front.contains_key(*k));
    parsed.body = Some(body);
    parsed
}

/// The `key: value` pairs of YAML front matter, and the text after it.
/// Only plain and quoted single-line values are read; the rest of the front
/// matter is dropped with it.
fn front_matter(text: &str) -> (HashMap<String, String>, &str) {
    let mut values = HashMap::new();
    let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) else {
        return (values, text);
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        if line == "---" || line == "..." {
            return (values, &rest[offset..]);
        }
        if let Some((key, value)) = line.split_once(':')
            && !key.starts_with([' ', '\t', '-'])
        {
            let value = value.trim();
            let value = if value.starts_with('"') {
                serde_json::from_str::<String>(value).unwrap_or_else(|_| value.trim_matches('"').to_owned())
            } else if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
                value[1..value.len() - 1].replace("''", "'")
            } else {
                value.to_owned()
            };
            values.insert(key.trim().to_owned(), value);
        }
    }
    // No closing line: it was not front matter.
    (HashMap::new(), text)
}

/// A path with `.` and `..` worked out, or `None` when it climbs out.
fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// `%20` and friends decoded; anything malformed is kept as written.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// What a link in a markdown file points at.
enum Target<'k> {
    Page(&'k str),
    File(String),
}

/// Rewrites the links of the imported files.
struct Links<'a> {
    archive: Option<&'a mut Archive>,
    root: &'a str,
    pages: &'a HashMap<&'a str, PageMeta>,
    /// Page keys by their name, lowercased, for `[[Name]]`.
    by_name: HashMap<String, &'a str>,
    /// Other files by their name, lowercased, for `![[picture.png]]`.
    files_by_name: HashMap<String, String>,
    /// Files already uploaded, by path, with their address.
    uploaded: HashMap<String, Option<String>>,
    state: &'a AppState,
    user: &'a User,
    org: &'a Org,
    files: usize,
}

impl<'a> Links<'a> {
    /// What `dest`, written in the file `key`, points at.
    fn resolve(&self, key: &str, dest: &str) -> Option<Target<'a>> {
        let path = dest.split(['#', '?']).next().unwrap_or("");
        let path = percent_decode(path);
        if path.is_empty() {
            return None;
        }
        let dir = parent_of(key).map(|d| format!("{d}/")).unwrap_or_default();
        let candidates = [normalize(&format!("{dir}{path}")), normalize(&path)];
        for candidate in candidates.into_iter().flatten() {
            let stem = if is_markdown(&candidate) {
                candidate.rsplit_once('.').map_or(candidate.as_str(), |(stem, _)| stem)
            } else {
                candidate.as_str()
            };
            if let Some((&page, _)) = self.pages.get_key_value(stem) {
                return Some(Target::Page(page));
            }
            let in_archive = format!("{}{candidate}", self.root);
            if !is_markdown(&candidate) && self.archive.as_ref().is_some_and(|a| a.paths().any(|p| p == in_archive)) {
                return Some(Target::File(candidate));
            }
        }
        None
    }

    /// Uploads a file of the archive once; its address for notes.
    fn upload(&mut self, path: &str) -> Option<String> {
        if let Some(done) = self.uploaded.get(path) {
            return done.clone();
        }
        let full = format!("{}{path}", self.root);
        let outcome = (|| {
            let bytes = self.archive.as_mut()?.bytes_of(&full)?;
            let name = base_name(path);
            let mime = crate::blobs::guess_mime(name);
            let sha = self.state.blobs.put_bytes(&bytes).ok()?;
            let info = self.state.store.add_blob(&self.org.id, name, mime, bytes.len() as i64, &sha, &self.user.id).ok()?;
            Some(info.path())
        })();
        if outcome.is_some() {
            self.files += 1;
        }
        self.uploaded.insert(path.to_owned(), outcome.clone());
        outcome
    }

    /// The page `[[name]]` means: a path from the top, or a name.
    fn wiki_target(&self, name: &str) -> Option<&'a str> {
        let name = name.trim();
        let name = if is_markdown(name) { name.rsplit_once('.').map_or(name, |(s, _)| s) } else { name };
        if let Some((&page, _)) = self.pages.get_key_value(name) {
            return Some(page);
        }
        self.by_name.get(&base_name(name).to_lowercase()).copied()
    }

    /// The body of the page imported from `key`, its links rewritten.
    fn rewrite(&mut self, key: &str, title: &str, body: &str, warnings: &mut Vec<String>) -> String {
        // Wikilinks and Obsidian embeds first, from the end so that the
        // spans found stay valid.
        let mut text = body.to_owned();
        let found = parse_links(body);
        for link in found.iter().rev() {
            let LinkTarget::Title(_) = &link.target else { continue };
            let inner = &body[link.start + 2..link.end - 2];
            let (target, alias) = match inner.split_once('|') {
                Some((t, a)) => (t, Some(a)),
                None => (inner, None),
            };
            let (name, heading) = match target.split_once('#') {
                Some((n, h)) => (n, Some(h)),
                None => (target, None),
            };
            let embed = link.start > 0 && body.as_bytes()[link.start - 1] == b'!';
            if embed && self.wiki_target(name).is_none() {
                // `![[picture.png]]`: a file found by its name anywhere.
                let file = self.files_by_name.get(&base_name(name.trim()).to_lowercase()).cloned();
                match file.and_then(|path| self.upload(&path)) {
                    Some(address) => {
                        let shown = name.trim();
                        let mime = crate::blobs::guess_mime(shown);
                        let markdown = if mime.starts_with("image/") || mime.starts_with("video/") {
                            format!("![{shown}]({address})")
                        } else {
                            format!("[{shown}]({address})")
                        };
                        text.replace_range(link.start - 1..link.end, &markdown);
                    }
                    None => warnings.push(format!("In “{title}”, the file “{}” is not in the archive", name.trim())),
                }
                continue;
            }
            // `[[Name]]` resolves by title; where the page got another
            // title than the file's name, say which.
            if let Some(page) = self.wiki_target(name).map(|key| &self.pages[key])
                && normalize_title(&page.title) != normalize_title(name)
            {
                let heading = heading.map(|h| format!("#{h}")).unwrap_or_default();
                let shown = alias.unwrap_or(name).trim();
                text.replace_range(link.start..link.end, &format!("[[{}{heading}|{shown}]]", page.title));
            }
        }

        // Then markdown links and pictures with relative destinations.
        rewrite_destinations(&text, |dest| {
            if dest.contains("://") || dest.starts_with(['#', '/']) || dest.starts_with("mailto:") || dest.starts_with(PAGE_SCHEME)
            {
                return None;
            }
            match self.resolve(key, dest) {
                Some(Target::Page(page)) => Some(format!("{PAGE_SCHEME}{}", self.pages[page].id)),
                Some(Target::File(path)) => self.upload(&path),
                None => {
                    warnings.push(format!("In “{title}”, the link to “{dest}” points at nothing in the archive"));
                    None
                }
            }
        })
    }
}

// ---- HTTP ----

#[derive(Deserialize)]
pub struct ImportQuery {
    /// The page to import under; the organization's top level without it.
    parent: Option<Id>,
    /// The uploaded file's name, which names a single markdown file's page.
    file: Option<String>,
}

/// Stores an upload under the files folder for reading; `upload-…` files
/// are left alone by the sweep while they are there.
pub async fn receive(state: &AppState, body: Body) -> AppResult<PathBuf> {
    let path = state.blobs.dir.join(format!("upload-import-{}", new_id()));
    if let Err(e) = state.blobs.write(body, &path).await {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(e);
    }
    Ok(path)
}

/// What a zip may unpack to: four times the largest upload.
pub fn unpack_limit(state: &AppState) -> u64 {
    state.blobs.max_bytes.saturating_mul(4)
}

/// `POST /api/orgs/{org}/import?parent=…&file=…` with the file as the body:
/// imports into the organization, for any member.
pub async fn import(
    State(state): State<AppState>,
    auth: Auth,
    Path(org): Path<Id>,
    Query(query): Query<ImportQuery>,
    body: Body,
) -> AppResult<Json<ImportReport>> {
    ops::require_org(&state, &auth.user, &org)?;
    let org = state.store.org(&org)?;
    let parent = match query.parent.filter(|p| !p.is_empty()) {
        Some(id) => {
            let page = state.store.page(&id)?;
            if page.org_id != org.id {
                return Err(AppError::bad("that page belongs to another organization"));
            }
            Some(page.id)
        }
        None => None,
    };
    let path = receive(&state, body).await?;
    let task_state = state.clone();
    let task_path = path.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let import = read(&task_path, query.file.as_deref(), unpack_limit(&task_state))?;
        run(&task_state, &auth.user, import, &org, parent.as_deref())
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()));
    let _ = tokio::fs::remove_file(&path).await;
    Ok(Json(outcome??))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::Arc;

    use clown_core::comments::{Anchor, NewThread};
    use clown_core::doc::{BoardEdge, Stroke};
    use zip::write::SimpleFileOptions;

    fn state() -> (AppState, PathBuf) {
        let store = Arc::new(crate::store::Store::in_memory().unwrap());
        let dir = std::env::temp_dir().join(format!("clown-import-md-{}", new_id()));
        let state = AppState {
            hub: Arc::new(crate::hub::Hub::new(store.clone())),
            blobs: Arc::new(crate::blobs::BlobStore::new(dir.clone(), 1 << 20).unwrap()),
            store,
            github: None,
        };
        (state, dir)
    }

    fn write_zip(path: &FsPath, files: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, bytes) in files {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    /// Titles of the organization's pages as an indented outline.
    fn outline(state: &AppState, org: &str) -> String {
        let pages = state.store.pages(org).unwrap();
        tree::flatten(&pages, |_| true)
            .iter()
            .map(|row| format!("{}{}\n", "  ".repeat(row.depth), row.page.title))
            .collect()
    }

    fn page_named(state: &AppState, org: &str, title: &str) -> (PageMeta, String, Board) {
        let page = state.store.pages(org).unwrap().into_iter().find(|p| p.title == title).unwrap();
        let (text, board) = state.hub.read(&page, |doc| (doc.text(), doc.board())).unwrap();
        (page, text, board)
    }

    fn node(id: &str, kind: NodeKind, page_id: Option<&str>, text: &str, x: f64) -> BoardNode {
        BoardNode {
            id: id.into(),
            kind,
            page_id: page_id.map(Into::into),
            text: text.into(),
            x,
            y: x / 2.,
            w: 320.,
            h: 140.,
            color: Some("blue".into()),
            scale: 1.25,
        }
    }

    /// An organization like the export test's, exported to a zip.
    fn exported(state: &AppState, dir: &FsPath) -> (PathBuf, Org, Vec<u8>) {
        let user = state.store.create_user("ann", "", "hash", false).unwrap();
        let org = state.store.create_org("Acme").unwrap();
        let store = &state.store;
        let png = b"\x89PNG picture".to_vec();
        let sha = state.blobs.put_bytes(&png).unwrap();
        let image = store.add_blob(&org.id, "shot.png", "image/png", png.len() as i64, &sha, &user.id).unwrap();
        let roadmap = store.create_page(&org.id, None, "Roadmap", &user.id).unwrap();
        let q1 = store.create_page(&org.id, Some(&roadmap.id), "Q1", &user.id).unwrap();
        let q2 = store.create_page(&org.id, Some(&roadmap.id), "Q2", &user.id).unwrap();
        let spec = store.create_page(&org.id, None, "Spec", &user.id).unwrap();
        let gone = store.create_page(&org.id, None, "Old", &user.id).unwrap();
        store.set_icon(&spec.id, Some("📐")).unwrap();
        store.set_whiteboard(&roadmap.id, true).unwrap();
        let q1_text = format!("See [the spec](page:{}) and [[Q2]].\n\n![shot]({})\n", spec.id, image.path());
        state.hub.edit(&q1, "ann", |doc| doc.set_text(&q1_text)).unwrap();
        state.hub.edit(&q2, "ann", |doc| doc.set_text("Second quarter")).unwrap();
        let board = Board {
            nodes: vec![
                node(BODY_NODE, NodeKind::Page, Some(&roadmap.id), "", 0.),
                node("a", NodeKind::Text, None, &format!("Note with ![p]({}) and [q1](page:{})", image.path(), q1.id), 400.),
                node("b", NodeKind::Page, Some(&spec.id), "", 800.),
                node("c", NodeKind::Page, Some(&gone.id), "", 1200.),
            ],
            edges: vec![BoardEdge {
                id: "e".into(),
                from: BODY_NODE.into(),
                to: "a".into(),
                label: "first".into(),
                color: "#ff0000".into(),
                from_side: "right".into(),
                to_side: "left".into(),
            }],
            strokes: vec![Stroke { id: "s".into(), points: vec![(1., 2.), (3., 4.5)], color: "#123456".into(), width: 3. }],
        };
        state
            .hub
            .edit(&roadmap, "ann", |doc| {
                doc.set_text("Roadmap intro")?;
                doc.set_board(&board)
            })
            .unwrap();
        store.trash_page(&gone.id).unwrap();
        // Comments: on the second "quarter" of two, on a card, and on the page, answered and resolved.
        state.hub.edit(&q2, "ann", |doc| doc.set_text("Second quarter, a good quarter")).unwrap();
        store.add_member(&org.id, &user.id, "member").unwrap();
        let (start, end) = state.hub.read(&q2, |doc| doc.anchor_text(23..30)).unwrap().unwrap();
        let about = |page: &PageMeta, anchor, body: &str| {
            let new = NewThread { anchor, body: body.into() };
            crate::comments::start(state, &user, None, &page.id, new).unwrap()
        };
        about(&q2, Anchor::Text { start, end, quote: "quarter".into() }, "Really?");
        about(&roadmap, Anchor::Card { node: "a".into() }, &format!("See [Q1](page:{})", q1.id));
        let done = about(&roadmap, Anchor::Page, "Done?");
        crate::comments::reply(state, &user, None, &done.id, "Yes").unwrap();
        crate::comments::resolve(state, &user, &done.id, true).unwrap();
        let out = dir.join("export.zip");
        crate::export::write_zip(state, &org, &out).unwrap();
        (out, org, png)
    }

    #[test]
    fn an_export_comes_back_exactly() {
        let (state, dir) = state();
        let (zip, old_org, png) = exported(&state, &dir);
        let admin = state.store.create_user("root", "", "hash", true).unwrap();

        let import = read(&zip, Some("Acme.zip"), 1 << 30).unwrap();
        assert!(matches!(import, Import::Exact(_)));
        assert_eq!(import.name().as_deref(), Some("Acme"));
        let org = state.store.create_org("Acme again").unwrap();
        let report = run(&state, &admin, import, &org, None).unwrap();
        assert_eq!((report.pages, report.files), (4, 1));
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("Missing page") || report.warnings[0].contains("not in the export"));

        // The tree, sibling order, icons and whiteboard flags.
        assert_eq!(outline(&state, &org.id), outline(&state, &old_org.id));
        let (spec, _, _) = page_named(&state, &org.id, "Spec");
        assert_eq!(spec.icon.as_deref(), Some("📐"));
        let (roadmap, roadmap_text, board) = page_named(&state, &org.id, "Roadmap");
        assert!(roadmap.whiteboard);
        assert_eq!(roadmap_text, "Roadmap intro");

        // Links and files point at the new pages and the new file.
        let new_blob = state.store.blob_files(&org.id).unwrap().remove(0).0;
        let (q1, q1_text, _) = page_named(&state, &org.id, "Q1");
        assert_eq!(q1_text, format!("See [the spec](page:{}) and [[Q2]].\n\n![shot]({})\n", spec.id, new_blob.path()));
        let stored = state.store.blob(&new_blob.id).unwrap().1;
        assert_eq!(std::fs::read(state.blobs.file(&stored)).unwrap(), png);

        // The comments, by name only, on the same words and the same card.
        let (q2, q2_text, _) = page_named(&state, &org.id, "Q2");
        let on_q2 = state.store.threads(&q2.id, None).unwrap();
        let Anchor::Text { start, end, quote } = &on_q2[0].anchor else { panic!("{on_q2:?}") };
        assert_eq!((quote.as_str(), q2_text.as_str()), ("quarter", "Second quarter, a good quarter"));
        assert_eq!(state.hub.read(&q2, |doc| doc.places().find_text(start, end, quote)).unwrap(), Some(23..30));
        let by = &on_q2[0].comments[0];
        assert_eq!((by.author.id.as_str(), by.author.name.as_str(), by.via_token.as_deref()), ("", "ann", Some("import")));
        let on_roadmap = state.store.threads(&roadmap.id, None).unwrap();
        let card = on_roadmap.iter().find(|t| t.anchor == Anchor::Card { node: "a".into() }).unwrap();
        assert_eq!(card.comments[0].body, format!("See [Q1](page:{})", q1.id));
        let done = on_roadmap.iter().find(|t| t.anchor == Anchor::Page).unwrap();
        assert_eq!(done.comments.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(), ["Done?", "Yes"]);
        assert_eq!(done.resolved_by.as_ref().unwrap().name, "ann");
        assert!(crate::inbox::list(&state, &admin).unwrap().notices.is_empty());

        // The whiteboard, node for node.
        let (_, _, old_board) = page_named(&state, &old_org.id, "Roadmap");
        assert_eq!(board.edges, old_board.edges);
        assert_eq!(board.strokes, old_board.strokes);
        assert_eq!(board.nodes.len(), 4);
        for (new, old) in board.nodes.iter().zip(&old_board.nodes) {
            assert_eq!((new.id.as_str(), new.x, new.y, new.w, new.h, new.scale), (old.id.as_str(), old.x, old.y, old.w, old.h, old.scale));
            assert_eq!(new.color, old.color);
        }
        let by_id = |id: &str| board.nodes.iter().find(|n| n.id == id).unwrap();
        assert_eq!(by_id(BODY_NODE).page_id.as_deref(), Some(roadmap.id.as_str()));
        assert_eq!(by_id("a").text, format!("Note with ![p]({}) and [q1](page:{})", new_blob.path(), q1.id));
        assert_eq!(by_id("b").page_id.as_deref(), Some(spec.id.as_str()));
        assert_eq!((by_id("c").kind, by_id("c").text.as_str()), (NodeKind::Text, "Missing page"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_export_without_its_exact_copy_comes_back_as_markdown() {
        let (state, dir) = state();
        let (zip, _, png) = exported(&state, &dir);
        // Copy the zip without `.clownnotes/`.
        let mut source = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
        let mut kept: Vec<(String, Vec<u8>)> = Vec::new();
        for i in 0..source.len() {
            let mut entry = source.by_index(i).unwrap();
            let name = entry.name().unwrap().to_string();
            if !name.contains(".clownnotes/") {
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                kept.push((name, bytes));
            }
        }
        let plain = dir.join("plain.zip");
        write_zip(&plain, &kept.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect::<Vec<_>>());

        let user = state.store.create_user("bob", "", "hash", false).unwrap();
        let import = read(&plain, None, 1 << 30).unwrap();
        assert!(matches!(import, Import::Markdown(_)));
        assert_eq!(import.name().as_deref(), Some("Acme"));
        let org = state.store.create_org("Plain").unwrap();
        let report = run(&state, &user, import, &org, None).unwrap();
        assert!(report.warnings.iter().any(|w| w.contains("no exact copy found")), "{:?}", report.warnings);
        assert_eq!(outline(&state, &org.id), "Roadmap\n  Q1\n  Q2\nSpec\n");
        assert_eq!(report.files, 1);

        let (spec, _, _) = page_named(&state, &org.id, "Spec");
        assert_eq!(spec.icon.as_deref(), Some("📐"));
        let (roadmap, text, board) = page_named(&state, &org.id, "Roadmap");
        assert!(roadmap.whiteboard && board.nodes.is_empty());
        let blob = state.store.blob_files(&org.id).unwrap().remove(0).0;
        let q1 = page_named(&state, &org.id, "Q1").0;
        assert_eq!(
            text,
            format!(
                "Roadmap intro\n\n---\n\n*first*\n\nNote with ![p]({}) and [q1](page:{})\n\n---\n\n\
                 [Spec](page:{})\n\n---\n\nDeleted page\n",
                blob.path(),
                q1.id,
                spec.id
            )
        );
        let stored = state.store.blob(&blob.id).unwrap().1;
        assert_eq!(std::fs::read(state.blobs.file(&stored)).unwrap(), png);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_obsidian_vault_imports_with_folders_files_and_links() {
        let (state, dir) = state();
        let path = dir.join("vault.zip");
        write_zip(
            &path,
            &[
                ("Vault/.obsidian/app.json", b"{}"),
                ("Vault/Home.md", b"---\ntags: [a]\nicon: \"\xf0\x9f\x8f\xa0\"\n---\nGo to [[Plan]], [[Plan#Goals|the goals]] and [[Ideas/Later]].\n\n![[diagram.png]]\n\n![[Plan#Goals]]\n\n[spec](Projects/Spec.md) and [missing](Nowhere.md)\n"),
                ("Vault/Projects/Plan.md", b"# Plan\n\n## Goals\n\nShip. Back [home](../Home.md).\n"),
                ("Vault/Projects/Spec.md", b"Spec body with [file](../attachments/report.pdf)"),
                ("Vault/Ideas/Later.md", b"Someday"),
                ("Vault/attachments/diagram.png", b"PNGDATA"),
                ("Vault/attachments/report.pdf", b"%PDF-1.4"),
                ("Vault/__MACOSX/._Home.md", b"junk"),
                ("../escape.md", b"outside"),
            ],
        );
        let user = state.store.create_user("ann", "", "hash", false).unwrap();
        let org = state.store.create_org("Notes").unwrap();
        let import = read(&path, None, 1 << 30).unwrap();
        assert_eq!(import.name().as_deref(), Some("Vault"));
        let report = run(&state, &user, import, &org, None).unwrap();
        assert_eq!(outline(&state, &org.id), "Home\nIdeas\n  Later\nProjects\n  Plan\n  Spec\n");
        assert_eq!(report.files, 2);
        assert!(report.warnings.iter().any(|w| w.contains("Nowhere.md")), "{:?}", report.warnings);
        assert!(report.warnings.iter().any(|w| w.contains("unsafe paths")), "{:?}", report.warnings);

        let (home, text, _) = page_named(&state, &org.id, "Home");
        assert_eq!(home.icon.as_deref(), Some("🏠"));
        let spec = page_named(&state, &org.id, "Spec").0;
        let files = state.store.blob_files(&org.id).unwrap();
        let picture = files.iter().find(|(b, _)| b.name == "diagram.png").unwrap().0.path();
        assert_eq!(
            text,
            format!(
                "Go to [[Plan]], [[Plan#Goals|the goals]] and [[Later|Ideas/Later]].\n\n![diagram.png]({picture})\n\n![[Plan#Goals]]\n\n\
                 [spec](page:{}) and [missing](Nowhere.md)\n",
                spec.id
            )
        );
        let (_, plan, _) = page_named(&state, &org.id, "Plan");
        assert_eq!(plan, format!("## Goals\n\nShip. Back [home](page:{}).\n", home.id));
        let (_, spec_text, _) = page_named(&state, &org.id, "Spec");
        let pdf = files.iter().find(|(b, _)| b.name == "report.pdf").unwrap().0.path();
        assert_eq!(spec_text, format!("Spec body with [file]({pdf})"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_notion_export_loses_its_ids() {
        let (state, dir) = state();
        let path = dir.join("notion.zip");
        let id = "0123456789abcdef0123456789abcdef";
        let other = "fedcba9876543210fedcba9876543210";
        let top = format!("Export-abc/Team Wiki {id}.md");
        let child = format!("Export-abc/Team Wiki {id}/Getting Started {other}.md");
        let image = format!("Export-abc/Team Wiki {id}/Getting Started {other}/photo.jpg");
        let top_text = format!("# Team Wiki\n\nStart with [Getting Started](Team%20Wiki%20{id}/Getting%20Started%20{other}.md).\n");
        let child_text = format!("# Getting Started\n\n![](Getting%20Started%20{other}/photo.jpg)\n");
        write_zip(&path, &[(&top, top_text.as_bytes()), (&child, child_text.as_bytes()), (&image, b"JPEG")]);
        let user = state.store.create_user("ann", "", "hash", false).unwrap();
        let org = state.store.create_org("Wiki").unwrap();
        let parent = state.store.create_page(&org.id, None, "Imported", &user.id).unwrap();
        let report = run(&state, &user, read(&path, None, 1 << 30).unwrap(), &org, Some(&parent.id)).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(outline(&state, &org.id), "Imported\n  Team Wiki\n    Getting Started\n");
        let started = page_named(&state, &org.id, "Getting Started");
        let (_, top_body, _) = page_named(&state, &org.id, "Team Wiki");
        assert_eq!(top_body, format!("Start with [Getting Started](page:{}).\n", started.0.id));
        let photo = state.store.blob_files(&org.id).unwrap().remove(0).0;
        assert_eq!(started.1, format!("![]({})\n", photo.path()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn single_files_and_bad_input() {
        let (state, dir) = state();
        let user = state.store.create_user("ann", "", "hash", false).unwrap();
        let org = state.store.create_org("One").unwrap();

        let md = dir.join("one");
        std::fs::write(&md, "---\ntitle: 'It''s here'\nwhiteboard: true\n---\nBody\n").unwrap();
        let report = run(&state, &user, read(&md, Some("note.md"), 1 << 30).unwrap(), &org, None).unwrap();
        assert_eq!(report.pages, 1);
        let (page, text, _) = page_named(&state, &org.id, "It's here");
        assert!(page.whiteboard);
        assert_eq!(text, "Body\n");
        std::fs::write(&md, "Just text").unwrap();
        run(&state, &user, read(&md, Some("C:\\docs\\Meeting notes.md"), 1 << 30).unwrap(), &org, None).unwrap();
        assert_eq!(page_named(&state, &org.id, "Meeting notes").1, "Just text");

        // Not text, not a zip.
        std::fs::write(&md, [0xff, 0xfe, 0, 1, 2]).unwrap();
        assert!(read(&md, None, 1 << 30).is_err());
        // An empty zip, and one whose markdown is not UTF-8.
        let empty = dir.join("empty.zip");
        write_zip(&empty, &[]);
        assert!(read(&empty, None, 1 << 30).is_err());
        let latin = dir.join("latin.zip");
        write_zip(&latin, &[("a.md", b"caf\xe9"), ("b.md", b"fine")]);
        let report = run(&state, &user, read(&latin, None, 1 << 30).unwrap(), &org, None).unwrap();
        assert_eq!(report.pages, 1);
        assert!(report.warnings.iter().any(|w| w.contains("not UTF-8")));
        // Too big once unpacked.
        assert!(read(&latin, None, 4).is_err());
        // A manifest from the future.
        let future = dir.join("future.zip");
        write_zip(&future, &[("X/.clownnotes/manifest.json", b"{\"format\": 99, \"org\": \"X\"}")]);
        let Err(error) = read(&future, None, 1 << 30) else { panic!("read a future format") };
        assert!(error.message().contains("format 99"), "{}", error.message());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn paths_are_kept_inside_the_archive() {
        assert_eq!(safe_path("a/./b\\c.md").as_deref(), Some("a/b/c.md"));
        assert_eq!(safe_path("../x"), None);
        assert_eq!(safe_path("a/../../x"), None);
        assert_eq!(safe_path("/etc/passwd"), None);
        assert_eq!(safe_path("C:/x"), None);
        assert_eq!(normalize("a/b/../c"), Some("a/c".into()));
        assert_eq!(normalize("../c"), None);
        assert_eq!(percent_decode("Team%20Wiki%2"), "Team Wiki%2");
        assert_eq!(strip_notion_id("Plan 0123456789abcdef0123456789abcdef"), "Plan");
        assert_eq!(strip_notion_id("Plan v2"), "Plan v2");
    }
}
