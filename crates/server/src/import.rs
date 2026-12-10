//! Importing an AFFiNE workspace.
//!
//! Two of AFFiNE's export formats are read:
//!
//! - the desktop app's workspace backup (`.affine`), a SQLite database of
//!   Yjs documents and blobs, which also carries the folder tree;
//! - a snapshot archive (`.zip` of `*.snapshot.json` files and `assets/`),
//!   which holds documents but no folders.
//!
//! Both are read into the same block tree, which becomes markdown. Images and
//! attachments become uploaded files, links between documents become links
//! between the new pages, and folders become pages holding their documents.
//!
//! A document's canvas (AFFiNE's edgeless mode) becomes the page's
//! whiteboard: each note on it a card, connectors between notes, shapes,
//! texts, pictures and linked pages the connectors join, freehand drawing
//! as pen lines. Only notes AFFiNE shows in page mode make up the page's
//! text, as there.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use clown_core::doc::{BODY_NODE, Stroke};
use clown_core::proto::ServerMsg;
use clown_core::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Map as JsonMap, Value, json};
use yrs::types::ToJson as _;
use yrs::types::text::YChange;
use yrs::updates::decoder::Decode as _;
use yrs::{Array as _, Doc, Map as _, MapRef, Out, ReadTxn as _, Text as _, Transact as _, Update};

use crate::AppState;
use crate::error::{AppError, AppResult};

/// A document or folder of the workspace, before it becomes a page.
struct Item {
    /// AFFiNE's id: a document id, or a folder's row id.
    key: String,
    parent: Option<String>,
    title: String,
    /// The document's blocks; `None` for a folder.
    root: Option<Value>,
    /// Sort key among siblings.
    order: String,
}

pub struct Workspace {
    pub name: Option<String>,
    items: Vec<Item>,
    source: Source,
    warnings: Vec<String>,
}

enum Source {
    Sqlite { conn: Connection, v2: bool },
    Zip { archive: zip::ZipArchive<File>, assets: HashMap<String, String> },
}

impl Source {
    /// A blob's bytes and media type, if the export has it.
    fn blob(&mut self, key: &str) -> Option<(Vec<u8>, Option<String>, Option<String>)> {
        match self {
            Source::Sqlite { conn, v2 } => {
                let sql = if *v2 {
                    "SELECT data, mime FROM blobs WHERE key = ?1 AND deleted_at IS NULL"
                } else {
                    "SELECT data, NULL FROM blobs WHERE key = ?1"
                };
                let found: Option<(Vec<u8>, Option<String>)> =
                    conn.query_row(sql, [key], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok()?;
                found.map(|(data, mime)| (data, mime.filter(|m| !m.is_empty()), None))
            }
            Source::Zip { archive, assets } => {
                let name = assets.get(key)?.clone();
                let mut file = archive.by_name(&name).ok()?;
                let mut data = Vec::new();
                file.read_to_end(&mut data).ok()?;
                let file_name = name.rsplit('/').next().map(str::to_owned);
                Some((data, None, file_name))
            }
        }
    }
}

/// Brings a workspace, already read with [`read`], into an organization,
/// as `user`: at its top level, or under the page `under`.
pub fn run(
    state: &AppState,
    user: &User,
    mut workspace: Workspace,
    org: &Org,
    under: Option<&str>,
) -> AppResult<ImportReport> {
    let mut report = ImportReport { org: Some(org.clone()), ..Default::default() };
    report.warnings.append(&mut workspace.warnings);

    // Parents before children, siblings in their order.
    let keys: HashSet<&str> = workspace.items.iter().map(|i| i.key.as_str()).collect();
    let mut by_parent: HashMap<Option<&str>, Vec<&Item>> = HashMap::new();
    for item in &workspace.items {
        let parent = item.parent.as_deref().filter(|p| keys.contains(p) && *p != item.key);
        by_parent.entry(parent).or_default().push(item);
    }
    for list in by_parent.values_mut() {
        list.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.title.cmp(&b.title)));
    }
    let mut ordered: Vec<(&Item, Option<&str>)> = Vec::new();
    let mut placed: HashSet<&str> = HashSet::new();
    // Depth-first, so a parent is created before what goes under it.
    fn walk<'a>(
        parent: Option<&'a str>,
        by_parent: &HashMap<Option<&'a str>, Vec<&'a Item>>,
        placed: &mut HashSet<&'a str>,
        out: &mut Vec<(&'a Item, Option<&'a str>)>,
        depth: usize,
    ) {
        if depth > 64 {
            return;
        }
        for item in by_parent.get(&parent).map(Vec::as_slice).unwrap_or_default() {
            if placed.insert(item.key.as_str()) {
                out.push((item, parent));
                walk(Some(item.key.as_str()), by_parent, placed, out, depth + 1);
            }
        }
    }
    walk(None, &by_parent, &mut placed, &mut ordered, 0);
    // Anything caught in a cycle of folders lands at the top level.
    for item in &workspace.items {
        if placed.insert(item.key.as_str()) {
            ordered.push((item, None));
        }
    }

    // First every page, so that links between them can be written.
    let mut pages: HashMap<String, PageMeta> = HashMap::new();
    for (item, parent) in &ordered {
        let parent_id = match parent {
            Some(p) => pages.get(*p).map(|p| p.id.clone()),
            None => under.map(str::to_owned),
        };
        let page = state.store.create_page(&org.id, parent_id.as_deref(), &item.title, &user.id)?;
        pages.insert(item.key.clone(), page);
        report.pages += 1;
    }

    let links: HashMap<String, (Id, String)> =
        pages.iter().map(|(key, page)| (key.clone(), (page.id.clone(), page.title.clone()))).collect();
    let mut uploaded: HashMap<String, Option<String>> = HashMap::new();
    for (item, _) in &ordered {
        let Some(root) = &item.root else { continue };
        let page = &pages[&item.key];
        let mut ctx = Render {
            links: &links,
            uploaded: &mut uploaded,
            source: &mut workspace.source,
            state,
            user,
            org,
            files: 0,
            warnings: Vec::new(),
            title: item.title.clone(),
        };
        let markdown = ctx.document(root);
        let board = ctx.board(root, &page.id);
        report.files += ctx.files;
        report.warnings.extend(ctx.warnings);
        if !markdown.trim().is_empty() || board.is_some() {
            state.hub.edit(page, &user.id, |doc| {
                doc.set_text(&markdown)?;
                if let Some(board) = &board {
                    doc.set_board(board)?;
                }
                Ok(())
            })?;
        }
    }
    state.hub.notify(&org.id, ServerMsg::TreeChanged { org: org.id.clone() });
    report.warnings.dedup();
    Ok(report)
}

/// Reads an AFFiNE export, failing when it is not one. The server picks
/// the reader in `import_md::read`; tests call this directly.
#[cfg(test)]
pub fn read(path: &Path) -> AppResult<Workspace> {
    let mut magic = [0u8; 16];
    let read = File::open(path).and_then(|mut f| f.read(&mut magic)).map_err(|e| AppError::Internal(e.to_string()))?;
    if read >= 15 && &magic[..15] == b"SQLite format 3" {
        read_sqlite(path)
    } else if read >= 4 && &magic[..4] == b"PK\x03\x04" {
        read_zip(path)
    } else {
        Err(AppError::bad(
            "this is not an AFFiNE export: expected a workspace backup (.affine) or a snapshot archive (.zip)",
        ))
    }
}

// ---- The desktop backup (.affine) ----

pub(crate) fn read_sqlite(path: &Path) -> AppResult<Workspace> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| AppError::bad(format!("the backup could not be opened: {e}")))?;
    let has = |table: &str| -> bool {
        conn.query_row("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    };
    let v2 = has("snapshots");
    if !has("updates") || !has("blobs") {
        return Err(AppError::bad("this SQLite file is not an AFFiNE workspace backup"));
    }
    let bad = |e: rusqlite::Error| AppError::bad(format!("the backup could not be read: {e}"));

    // Every document's binary pieces, in the order they were written.
    let mut parts: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
    let root_id: String;
    if v2 {
        root_id = conn.query_row("SELECT space_id FROM meta LIMIT 1", [], |r| r.get(0)).optional().map_err(bad)?.unwrap_or_default();
        let mut stmt = conn.prepare("SELECT doc_id, data FROM snapshots").map_err(bad)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))).map_err(bad)?;
        for row in rows {
            let (id, data) = row.map_err(bad)?;
            parts.entry(id).or_default().push(data);
        }
        let mut stmt = conn.prepare("SELECT doc_id, data FROM updates ORDER BY created_at").map_err(bad)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))).map_err(bad)?;
        for row in rows {
            let (id, data) = row.map_err(bad)?;
            parts.entry(id).or_default().push(data);
        }
    } else {
        // The first format: one table of updates; the root document has no id.
        root_id = String::new();
        let mut stmt = conn.prepare("SELECT doc_id, data FROM updates ORDER BY id").map_err(bad)?;
        let rows =
            stmt.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Vec<u8>>(1)?))).map_err(bad)?;
        for row in rows {
            let (id, data) = row.map_err(bad)?;
            parts.entry(id.unwrap_or_default()).or_default().push(data);
        }
    }

    let mut warnings = Vec::new();
    let load = |id: &str, warnings: &mut Vec<String>| -> Option<Doc> {
        let pieces = parts.get(id)?;
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            for piece in pieces {
                match Update::decode_v1(piece) {
                    Ok(update) => {
                        if let Err(e) = txn.apply_update(update) {
                            warnings.push(format!("part of document {id} could not be read: {e}"));
                        }
                    }
                    Err(e) => warnings.push(format!("part of document {id} could not be read: {e}")),
                }
            }
        }
        Some(doc)
    };

    // The root document lists the documents and names the workspace.
    let root = load(&root_id, &mut warnings).ok_or_else(|| AppError::bad("the backup has no workspace document"))?;
    let meta = {
        let map = root.get_or_insert_map("meta");
        let txn = root.transact();
        any_to_json(&map.to_json(&txn))
    };
    let name = meta.get("name").and_then(Value::as_str).map(str::to_owned).filter(|n| !n.trim().is_empty());
    let mut items = Vec::new();
    let mut listed = HashSet::new();
    for page in meta.get("pages").and_then(Value::as_array).into_iter().flatten() {
        let Some(id) = page.get("id").and_then(Value::as_str) else { continue };
        if page.get("trash").and_then(Value::as_bool) == Some(true) || !listed.insert(id.to_owned()) {
            continue;
        }
        let meta_title = page.get("title").and_then(Value::as_str).unwrap_or("").to_owned();
        let created = page.get("createDate").and_then(Value::as_f64).unwrap_or(0.);
        let root = match load(id, &mut warnings) {
            Some(doc) => blocks_of(&doc),
            None => {
                warnings.push(format!("“{}” has no content in the backup", if meta_title.is_empty() { id } else { &meta_title }));
                None
            }
        };
        let title = root.as_ref().map(|r| plain(r.pointer("/props/title"))).filter(|t| !t.trim().is_empty()).unwrap_or(meta_title);
        items.push(Item {
            key: id.to_owned(),
            parent: None,
            title,
            root: Some(root.unwrap_or(Value::Null)),
            order: format!("1{created:020.0}"),
        });
    }

    // Folders from the "Organize" section of the sidebar.
    let folder_doc = parts.keys().find(|id| id.starts_with("db$") && id.ends_with("folders")).cloned();
    if let Some(folder_doc) = folder_doc
        && let Some(doc) = load(&folder_doc, &mut warnings)
    {
        let names: Vec<String> = doc.transact().root_refs().map(|(name, _)| name.to_owned()).collect();
        let mut rows = Vec::new();
        for name in names {
            let map = doc.get_or_insert_map(name.as_str());
            let txn = doc.transact();
            rows.push(any_to_json(&map.to_json(&txn)));
        }
        let rows: Vec<&Value> = rows.iter().filter(|r| r.get("$$DELETED").and_then(Value::as_bool) != Some(true)).collect();
        let str_of = |row: &Value, key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
        for row in &rows {
            let (Some(id), Some(kind)) = (str_of(row, "id"), str_of(row, "type")) else { continue };
            let parent = str_of(row, "parentId").filter(|p| !p.is_empty());
            let index = str_of(row, "index").unwrap_or_default();
            match kind.as_str() {
                "folder" => items.push(Item {
                    key: id,
                    parent,
                    title: str_of(row, "data").unwrap_or_else(|| "Folder".into()),
                    root: None,
                    order: format!("0{index}"),
                }),
                "doc" => {
                    // A document in a folder goes under it (the first folder, if several).
                    let Some(doc_id) = str_of(row, "data") else { continue };
                    if let Some(item) = items.iter_mut().find(|i| i.key == doc_id && i.root.is_some())
                        && item.parent.is_none()
                    {
                        item.parent = parent;
                        item.order = format!("0{index}");
                    }
                }
                _ => {}
            }
        }
    }
    Ok(Workspace { name, items, source: Source::Sqlite { conn, v2 }, warnings })
}

/// The block tree of a document, from its `affine:page` block down.
fn blocks_of(doc: &Doc) -> Option<Value> {
    let blocks = doc.get_or_insert_map("blocks");
    let txn = doc.transact();
    let mut all: HashMap<String, MapRef> = HashMap::new();
    for (id, value) in blocks.iter(&txn) {
        if let Out::YMap(map) = value {
            all.insert(id.to_owned(), map);
        }
    }
    let flavour = |map: &MapRef| match map.get(&txn, "sys:flavour") {
        Some(Out::Any(yrs::Any::String(s))) => s.to_string(),
        _ => String::new(),
    };
    let root = all.iter().find(|(_, map)| flavour(map) == "affine:page").map(|(id, _)| id.clone())?;
    fn build<T: yrs::ReadTxn>(
        id: &str,
        all: &HashMap<String, MapRef>,
        txn: &T,
        seen: &mut HashSet<String>,
        depth: usize,
    ) -> Option<Value> {
        if depth > 100 || !seen.insert(id.to_owned()) {
            return None;
        }
        let map = all.get(id)?;
        let mut props = JsonMap::new();
        let mut flavour = String::new();
        let mut children = Vec::new();
        for (key, value) in map.iter(txn) {
            if key == "sys:flavour" {
                if let Out::Any(yrs::Any::String(s)) = &value {
                    flavour = s.to_string();
                }
            } else if key == "sys:children" {
                if let Out::YArray(list) = &value {
                    for child in list.iter(txn) {
                        if let Out::Any(yrs::Any::String(child)) = child {
                            children.push(child.to_string());
                        }
                    }
                }
            } else if let Some(name) = key.strip_prefix("prop:") {
                let value = match &value {
                    Out::YText(text) => {
                        let delta: Vec<Value> = text
                            .diff(txn, YChange::identity)
                            .into_iter()
                            .filter_map(|d| {
                                let Out::Any(yrs::Any::String(s)) = &d.insert else { return None };
                                let mut op = json!({ "insert": s.to_string() });
                                if let Some(attrs) = &d.attributes {
                                    let attrs: JsonMap<String, Value> =
                                        attrs.iter().map(|(k, v)| (k.to_string(), any_to_json(v))).collect();
                                    op["attributes"] = Value::Object(attrs);
                                }
                                Some(op)
                            })
                            .collect();
                        json!({ "delta": delta })
                    }
                    other => any_to_json(&other.to_json(txn)),
                };
                props.insert(name.to_owned(), value);
            }
        }
        let children: Vec<Value> = children.iter().filter_map(|c| build(c, all, txn, seen, depth + 1)).collect();
        Some(json!({ "id": id, "flavour": flavour, "props": unflatten(props), "children": children }))
    }
    build(&root, &all, &txn, &mut HashSet::new(), 0)
}

/// Turns `rows.r1.order`-style keys (how some blocks store nested data) into
/// nested objects.
fn unflatten(props: JsonMap<String, Value>) -> Value {
    let mut out = JsonMap::new();
    for (key, value) in props {
        let parts: Vec<&str> = key.split('.').collect();
        let mut node = &mut out;
        for (i, part) in parts.iter().enumerate() {
            if i + 1 == parts.len() {
                node.insert((*part).to_owned(), value.clone());
            } else {
                let next = node.entry((*part).to_owned()).or_insert_with(|| Value::Object(JsonMap::new()));
                if !next.is_object() {
                    *next = Value::Object(JsonMap::new());
                }
                node = next.as_object_mut().expect("just made an object");
            }
        }
    }
    Value::Object(out)
}

fn any_to_json(any: &yrs::Any) -> Value {
    use yrs::Any;
    match any {
        Any::Null | Any::Undefined => Value::Null,
        Any::Bool(b) => Value::Bool(*b),
        Any::Number(n) => match *n {
            yrs::Number::Int(i) => json!(i),
            yrs::Number::Float(f) => json!(f),
        },
        Any::String(s) => Value::String(s.to_string()),
        Any::Buffer(_) => Value::Null,
        Any::Array(items) => Value::Array(items.iter().map(any_to_json).collect()),
        Any::Map(map) => Value::Object(map.iter().map(|(k, v)| (k.to_string(), any_to_json(v))).collect()),
    }
}

// ---- The snapshot archive (.zip) ----

pub(crate) fn read_zip(path: &Path) -> AppResult<Workspace> {
    let file = File::open(path).map_err(|e| AppError::Internal(e.to_string()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| AppError::bad(format!("the archive could not be read: {e}")))?;
    let mut items = Vec::new();
    let mut assets = HashMap::new();
    let mut warnings = Vec::new();
    let names: Vec<String> = archive.file_names().filter_map(|n| n.ok().map(|n| n.into_owned())).collect();
    for name in &names {
        if let Some(rest) = name.split("assets/").nth(1).filter(|r| !r.is_empty() && !r.ends_with('/')) {
            let stem = rest.rsplit_once('.').map_or(rest, |(stem, _)| stem);
            assets.insert(stem.to_owned(), name.clone());
        }
    }
    for name in names.iter().filter(|n| n.ends_with(".snapshot.json")) {
        let mut text = String::new();
        if let Err(e) = archive.by_name(name).map_err(|e| e.to_string()).and_then(|mut f| f.read_to_string(&mut text).map_err(|e| e.to_string())) {
            warnings.push(format!("{name} could not be read: {e}"));
            continue;
        }
        let Ok(snapshot) = serde_json::from_str::<Value>(&text) else {
            warnings.push(format!("{name} is not valid JSON"));
            continue;
        };
        let Some(id) = snapshot.pointer("/meta/id").and_then(Value::as_str) else { continue };
        let meta_title = snapshot.pointer("/meta/title").and_then(Value::as_str).unwrap_or("").to_owned();
        let created = snapshot.pointer("/meta/createDate").and_then(Value::as_f64).unwrap_or(0.);
        let root = snapshot.get("blocks").cloned().unwrap_or(Value::Null);
        let title = Some(plain(root.pointer("/props/title"))).filter(|t| !t.trim().is_empty()).unwrap_or(meta_title);
        items.push(Item { key: id.to_owned(), parent: None, title, root: Some(root), order: format!("1{created:020.0}") });
    }
    if items.is_empty() {
        return Err(AppError::bad("the archive holds no AFFiNE documents (*.snapshot.json)"));
    }
    Ok(Workspace { name: None, items, source: Source::Zip { archive, assets }, warnings })
}

// ---- Blocks to markdown ----

/// The text of a rich-text property, without formatting.
fn plain(text: Option<&Value>) -> String {
    let Some(text) = text else { return String::new() };
    if let Some(s) = text.as_str() {
        return s.to_owned();
    }
    text.get("delta")
        .and_then(Value::as_array)
        .map(|ops| ops.iter().filter_map(|op| op.get("insert").and_then(Value::as_str)).collect())
        .unwrap_or_default()
}

struct Render<'a> {
    links: &'a HashMap<String, (Id, String)>,
    /// Blob keys already uploaded, with the path notes use for them.
    uploaded: &'a mut HashMap<String, Option<String>>,
    source: &'a mut Source,
    state: &'a AppState,
    user: &'a User,
    org: &'a Org,
    files: usize,
    warnings: Vec<String>,
    title: String,
}

/// A piece of the note, and whether it is a list item (list items are
/// written without blank lines between them).
struct Chunk {
    text: String,
    list: bool,
}

impl Render<'_> {
    /// The page's text: the notes AFFiNE shows in page mode.
    fn document(&mut self, root: &Value) -> String {
        let shown: Vec<Value> = children(root).iter().filter(|b| in_doc(b)).cloned().collect();
        self.markdown_of(&shown)
    }

    fn markdown_of(&mut self, blocks: &[Value]) -> String {
        let mut chunks = Vec::new();
        for child in blocks {
            self.block(child, 0, &mut chunks);
        }
        let mut out = String::new();
        let mut previous_list = false;
        for (i, chunk) in chunks.iter().enumerate() {
            if i > 0 {
                out.push_str(if previous_list && chunk.list { "\n" } else { "\n\n" });
            }
            out.push_str(&chunk.text);
            previous_list = chunk.list;
        }
        out
    }

    fn warn(&mut self, what: &str) {
        let message = format!("“{}”: {what}", self.title);
        if !self.warnings.contains(&message) {
            self.warnings.push(message);
        }
    }

    /// Writes one block, and what is inside it, as chunks. `indent` is the
    /// column list items start at.
    fn block(&mut self, block: &Value, indent: usize, out: &mut Vec<Chunk>) {
        let flavour = block.get("flavour").and_then(Value::as_str).unwrap_or("");
        let props = block.get("props").cloned().unwrap_or(Value::Null);
        let prop = |name: &str| props.get(name);
        let kind = prop("type").and_then(Value::as_str).unwrap_or("");
        let pad = " ".repeat(indent);
        let push = |out: &mut Vec<Chunk>, text: String| out.push(Chunk { text, list: false });
        match flavour {
            "affine:note" | "affine:frame" | "affine:edgeless-text" => {
                for child in children(block) {
                    self.block(child, indent, out);
                }
                return;
            }
            // The canvas becomes the whiteboard; see `board`.
            "affine:surface" => return,
            "affine:paragraph" => {
                let text = self.inline(prop("text"));
                if !text.trim().is_empty() {
                    let line = match kind {
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            let level: usize = kind[1..].parse().unwrap_or(1);
                            format!("{} {}", "#".repeat(level), text.replace('\n', " "))
                        }
                        "quote" => quote(&text),
                        _ => escape_line_start(&text),
                    };
                    // Under a list item it continues the item; after a block
                    // that broke the list off, indented, it would read as code.
                    if indent > 0 && out.last().is_some_and(|chunk| chunk.list) {
                        out.push(Chunk { text: indent_lines(&line, &pad), list: true });
                    } else {
                        push(out, line);
                    }
                }
            }
            "affine:list" => {
                let text = escape_line_start(&self.inline(prop("text")));
                let marker = match kind {
                    "numbered" => format!("{}. ", prop("order").and_then(Value::as_i64).unwrap_or(1).max(1)),
                    "todo" if prop("checked").and_then(Value::as_bool) == Some(true) => "- [x] ".to_owned(),
                    "todo" => "- [ ] ".to_owned(),
                    _ => "- ".to_owned(),
                };
                let width = if kind == "todo" { 2 } else { marker.len() };
                let continuation = " ".repeat(indent + width);
                let mut item = format!("{pad}{marker}");
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        item.push('\n');
                        item.push_str(&continuation);
                    }
                    item.push_str(line);
                }
                out.push(Chunk { text: item, list: true });
                for child in children(block) {
                    self.block(child, indent + width, out);
                }
                return;
            }
            "affine:code" => {
                let code = plain(prop("text"));
                let language = prop("language").and_then(Value::as_str).unwrap_or("");
                let fence = "`".repeat(longest_run(&code, '`').max(2) + 1);
                push(out, format!("{fence}{language}\n{code}\n{fence}"));
            }
            "affine:divider" => push(out, "---".to_owned()),
            "affine:latex" => {
                let latex = prop("latex").and_then(Value::as_str).unwrap_or("");
                let latex = latex.trim();
                if !latex.is_empty() {
                    push(out, format!("$$\n{latex}\n$$"));
                }
            }
            "affine:image" => {
                let key = prop("sourceId").and_then(Value::as_str).unwrap_or("");
                let caption = prop("caption").and_then(Value::as_str).unwrap_or("").to_owned();
                match self.file(key, None, None) {
                    Some((path, name)) => {
                        let alt = if caption.trim().is_empty() { name } else { caption };
                        push(out, format!("![{}]({path})", alt_text(&alt)));
                    }
                    None => self.warn("an image was missing from the export"),
                }
            }
            "affine:attachment" => {
                let key = prop("sourceId").and_then(Value::as_str).unwrap_or("");
                let name = prop("name").and_then(Value::as_str);
                let mime = prop("type").and_then(Value::as_str);
                match self.file(key, name, mime) {
                    Some((path, name)) => {
                        let media = mime.is_some_and(|m| m.starts_with("image/") || m.starts_with("video/"));
                        let bang = if media { "!" } else { "" };
                        push(out, format!("{bang}[{}]({path})", alt_text(&name)));
                    }
                    None => self.warn("an attachment was missing from the export"),
                }
            }
            "affine:embed-linked-doc" | "affine:embed-synced-doc" => {
                if let Some(id) = prop("pageId").and_then(Value::as_str) {
                    push(out, self.page_link(id, prop("title").and_then(Value::as_str)));
                }
            }
            "affine:callout" => {
                let icon = props.pointer("/icon/unicode").and_then(Value::as_str).unwrap_or("");
                let mut inner = Vec::new();
                let own = self.inline(prop("text"));
                if !own.trim().is_empty() {
                    inner.push(Chunk { text: own, list: false });
                }
                for child in children(block) {
                    self.block(child, 0, &mut inner);
                }
                let body: Vec<String> = inner.into_iter().map(|c| c.text).collect();
                let body = body.join("\n\n");
                let body = if icon.is_empty() { body } else { format!("{icon} {body}") };
                push(out, quote(&body));
                return;
            }
            "affine:table" => {
                if let Some(table) = self.table(&props) {
                    push(out, table);
                }
            }
            "affine:database" => {
                let title = self.inline(prop("title"));
                if !title.trim().is_empty() {
                    push(out, format!("**{}**", title.trim()));
                }
                self.warn("a database was imported as a list of its rows");
                for child in children(block) {
                    let mut row = child.clone();
                    if row.get("flavour").and_then(Value::as_str) == Some("affine:paragraph") {
                        row["flavour"] = json!("affine:list");
                        row["props"]["type"] = json!("bulleted");
                    }
                    self.block(&row, indent, out);
                }
                return;
            }
            _ => {
                if let Some(url) = prop("url").and_then(Value::as_str).filter(|u| !u.is_empty()) {
                    let title = prop("title").and_then(Value::as_str).filter(|t| !t.trim().is_empty()).unwrap_or(url);
                    push(out, format!("[{}]({})", alt_text(title), url.replace(' ', "%20")));
                } else if prop("text").is_some() {
                    let text = self.inline(prop("text"));
                    if !text.trim().is_empty() {
                        push(out, escape_line_start(&text));
                    }
                } else if !flavour.is_empty() && children(block).is_empty() {
                    self.warn(&format!("a block of a kind this app does not have ({flavour}) was left out"));
                }
            }
        }
        for child in children(block) {
            self.block(child, indent, out);
        }
    }

    fn page_link(&self, affine_id: &str, title: Option<&str>) -> String {
        match self.links.get(affine_id) {
            Some((id, page_title)) => {
                let text = title.filter(|t| !t.trim().is_empty()).unwrap_or(page_title);
                format!("[{}](page:{id})", alt_text(text))
            }
            None => format!("[{}]()", alt_text(title.unwrap_or("Missing page"))),
        }
    }

    /// Uploads a blob once; returns the path notes use and its file name.
    fn file(&mut self, key: &str, name: Option<&str>, mime: Option<&str>) -> Option<(String, String)> {
        if key.is_empty() {
            return None;
        }
        if let Some(done) = self.uploaded.get(key) {
            let path = done.clone()?;
            let shown = path.rsplit('/').next().unwrap_or("file").to_owned();
            return Some((path, name.map(str::to_owned).unwrap_or(shown)));
        }
        let outcome = (|| {
            let (bytes, stored_mime, file_name) = self.source.blob(key)?;
            let mime = mime
                .map(str::to_owned)
                .or(stored_mime)
                .or_else(|| file_name.as_deref().map(|n| crate::blobs::guess_mime(n).to_owned()))
                .or_else(|| sniff(&bytes).map(str::to_owned))
                .unwrap_or_else(|| "application/octet-stream".to_owned());
            let name = name
                .map(str::to_owned)
                .or(file_name)
                .unwrap_or_else(|| format!("{}{}", &key[..key.len().min(12)], extension(&mime)));
            let sha = self.state.blobs.put_bytes(&bytes).ok()?;
            let info =
                self.state.store.add_blob(&self.org.id, &name, &mime, bytes.len() as i64, &sha, &self.user.id).ok()?;
            Some((info.path(), name))
        })();
        self.uploaded.insert(key.to_owned(), outcome.as_ref().map(|(path, _)| path.clone()));
        if outcome.is_some() {
            self.files += 1;
        }
        outcome
    }

    /// Rich text as inline markdown.
    fn inline(&self, text: Option<&Value>) -> String {
        let Some(text) = text else { return String::new() };
        if let Some(s) = text.as_str() {
            let mut out = String::new();
            escape(s, &mut out);
            return out;
        }
        let Some(ops) = text.get("delta").and_then(Value::as_array) else { return String::new() };
        // Neighbouring pieces with the same formatting are written as one.
        let mut runs: Vec<(String, JsonMap<String, Value>)> = Vec::new();
        for op in ops {
            let Some(insert) = op.get("insert").and_then(Value::as_str) else { continue };
            let attrs = op.get("attributes").and_then(Value::as_object).cloned().unwrap_or_default();
            match runs.last_mut() {
                Some((text, last)) if *last == attrs && !attrs.contains_key("reference") => text.push_str(insert),
                _ => runs.push((insert.to_owned(), attrs)),
            }
        }
        let mut out = String::new();
        for (text, attrs) in runs {
            if let Some(reference) = attrs.get("reference") {
                let id = reference.get("pageId").and_then(Value::as_str).unwrap_or("");
                let title = reference.get("title").and_then(Value::as_str);
                out.push_str(&self.page_link(id, title));
                continue;
            }
            // An inline formula stands on a placeholder character.
            if let Some(latex) = attrs.get("latex").and_then(Value::as_str).map(str::trim).filter(|l| !l.is_empty()) {
                out.push_str(&format!("${latex}$"));
                continue;
            }
            if attrs.get("code").and_then(Value::as_bool) == Some(true) {
                let ticks = "`".repeat(longest_run(&text, '`') + 1);
                let pad = if text.starts_with('`') || text.ends_with('`') { " " } else { "" };
                out.push_str(&format!("{ticks}{pad}{text}{pad}{ticks}"));
                continue;
            }
            // Emphasis cannot start or end on a space: those stay outside.
            let lead = &text[..text.len() - text.trim_start().len()];
            let trail = &text[text.trim_end().len()..];
            let core = text.trim();
            if core.is_empty() {
                out.push_str(&text);
                continue;
            }
            let on = |name: &str| attrs.get(name).and_then(Value::as_bool) == Some(true);
            let mut open = String::new();
            let mut close = String::new();
            let link = attrs.get("link").and_then(Value::as_str).filter(|l| !l.is_empty());
            if link.is_some() {
                open.push('[');
            }
            // Colours are kept as this app writes them.
            let tint = |name: &str| attrs.get(name).and_then(Value::as_str).and_then(tint_name);
            let tints: Vec<String> = [("color", tint("color")), ("background", tint("background"))]
                .into_iter()
                .filter_map(|(property, name)| Some(format!("{property}: {}", name?)))
                .collect();
            if !tints.is_empty() {
                open.push_str(&format!("<span style=\"{}\">", tints.join("; ")));
                close.push_str("</span>");
            }
            for (name, start, end) in
                [("bold", "**", "**"), ("italic", "*", "*"), ("strike", "~~", "~~"), ("underline", "<u>", "</u>")]
            {
                if on(name) {
                    open.push_str(start);
                    close.insert_str(0, end);
                }
            }
            if let Some(link) = link {
                close.push_str(&format!("]({})", link.replace(' ', "%20")));
            }
            out.push_str(lead);
            out.push_str(&open);
            escape(core, &mut out);
            out.push_str(&close);
            out.push_str(trail);
        }
        out
    }

    fn table(&mut self, props: &Value) -> Option<String> {
        let sorted = |key: &str, id_key: &str| -> Vec<String> {
            let mut list: Vec<(String, String)> = props
                .get(key)
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .map(|(id, v)| {
                            let id = v.get(id_key).and_then(Value::as_str).unwrap_or(id).to_owned();
                            (v.get("order").and_then(Value::as_str).unwrap_or("").to_owned(), id)
                        })
                        .collect()
                })
                .unwrap_or_default();
            list.sort();
            list.into_iter().map(|(_, id)| id).collect()
        };
        let rows = sorted("rows", "rowId");
        let columns = sorted("columns", "columnId");
        if rows.is_empty() || columns.is_empty() {
            return None;
        }
        let cells = props.get("cells");
        let mut lines = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            let values: Vec<String> = columns
                .iter()
                .map(|column| {
                    let text = cells.and_then(|c| c.get(format!("{row}:{column}"))).and_then(|c| c.get("text"));
                    self.inline(text).replace('\n', " ").replace('|', "\\|")
                })
                .collect();
            lines.push(format!("| {} |", values.join(" | ")));
            if r == 0 {
                lines.push(format!("|{}", " --- |".repeat(columns.len())));
            }
        }
        Some(lines.join("\n"))
    }
}

// ---- The canvas to a whiteboard ----

impl Render<'_> {
    /// The page's whiteboard, made from AFFiNE's canvas, when the document
    /// has anything on it beyond the notes of its page.
    fn board(&mut self, root: &Value, page_id: &Id) -> Option<Board> {
        let mut board = Board::default();
        // AFFiNE's ids of what became a card, with the card's id and bounds.
        let mut cards: HashMap<String, (Id, [f64; 4])> = HashMap::new();
        // Bounds of everything on the canvas, for connectors ending on what
        // did not become a card.
        let mut bounds: HashMap<String, [f64; 4]> = HashMap::new();
        let mut canvas_only = false;
        let mut body_placed = false;

        for note in children(root).iter().filter(|b| flavour(b) == "affine:note") {
            let id = block_id(note);
            let Some(rect) = xywh(note.pointer("/props/xywh")) else { continue };
            bounds.insert(id.clone(), rect);
            // The first note of the page is the page itself on the board.
            if in_doc(note) && !body_placed {
                body_placed = true;
                let body = card(BODY_NODE.to_owned(), NodeKind::Page, Some(page_id.clone()), String::new(), rect);
                board.nodes.push(BoardNode { scale: note_scale(note), ..body });
                cards.insert(id, (BODY_NODE.to_owned(), rect));
                continue;
            }
            canvas_only |= !in_doc(note);
            let text = self.markdown_of(children(note));
            board.nodes.push(BoardNode { scale: note_scale(note), ..card(id.clone(), NodeKind::Text, None, text, rect) });
            cards.insert(id.clone(), (id, rect));
        }

        let surface = children(root).iter().find(|b| flavour(b) == "affine:surface");
        for block in surface.map(children).unwrap_or_default() {
            canvas_only = true;
            let id = block_id(block);
            let Some(rect) = xywh(block.pointer("/props/xywh")) else { continue };
            bounds.insert(id.clone(), rect);
            let node = match flavour(block) {
                // Frames are regions drawn behind what is on them; the board has none.
                "affine:frame" => continue,
                "affine:embed-linked-doc" | "affine:embed-synced-doc" => {
                    let Some((page, _)) = block.pointer("/props/pageId").and_then(Value::as_str).and_then(|p| self.links.get(p))
                    else {
                        continue;
                    };
                    let size = [rect[0], rect[1], rect[2].clamp(180., 360.), 52.];
                    card(id.clone(), NodeKind::Page, Some(page.clone()), String::new(), size)
                }
                _ => {
                    let text = self.markdown_of(std::slice::from_ref(block));
                    if text.trim().is_empty() {
                        continue;
                    }
                    card(id.clone(), NodeKind::Text, None, text, rect)
                }
            };
            cards.insert(id.clone(), (id, rect));
            board.nodes.push(node);
        }

        let empty = JsonMap::new();
        let elements = surface.and_then(|s| s.pointer("/props/elements")).and_then(Value::as_object).unwrap_or(&empty);
        // Boxed in the Yjs document as `{ type, value }`.
        let elements = match elements.get("value").and_then(Value::as_object) {
            Some(value) if elements.get("type").and_then(Value::as_str).is_some_and(|t| t.contains("native")) => value,
            _ => elements,
        };
        canvas_only |= !elements.is_empty();
        let mut shapes_without_text = HashSet::new();
        for (id, element) in elements {
            let kind = element.get("type").and_then(Value::as_str).unwrap_or("");
            let rect = xywh(element.get("xywh"));
            if let Some(rect) = rect {
                bounds.insert(id.clone(), rect);
            }
            match kind {
                "shape" | "text" => {
                    let Some(rect) = rect else { continue };
                    let text = self.inline(element.get("text"));
                    if text.trim().is_empty() {
                        shapes_without_text.insert(id.clone());
                    }
                    board.nodes.push(card(id.clone(), NodeKind::Text, None, text, rect));
                    cards.insert(id.clone(), (id.clone(), rect));
                }
                "brush" | "highlighter" => {
                    let (Some(rect), Some(points)) = (rect, element.get("points").and_then(Value::as_array)) else { continue };
                    let Some(color) = ink(element.get("color")) else { continue };
                    // Points are relative to the drawing's box.
                    let points: Vec<(f64, f64)> = points
                        .iter()
                        .filter_map(|p| Some((rect[0] + p.get(0)?.as_f64()?, rect[1] + p.get(1)?.as_f64()?)))
                        .collect();
                    if points.len() >= 2 {
                        let width = element.get("lineWidth").and_then(Value::as_f64).unwrap_or(4.);
                        board.strokes.push(Stroke { id: id.clone(), points, color, width });
                    }
                }
                _ => {}
            }
        }

        for (id, element) in elements {
            match element.get("type").and_then(Value::as_str).unwrap_or("") {
                "connector" => {
                    let (from, to) = (element.get("source"), element.get("target"));
                    let (from_end, to_end) = (from, to);
                    let end_card = |end: Option<&Value>| -> Option<Id> {
                        let id = end?.get("id")?.as_str()?;
                        cards.get(id).map(|(card, _)| card.clone())
                    };
                    if let (Some(from), Some(to)) = (end_card(from), end_card(to)) {
                        if from != to {
                            let label = plain(element.get("text"));
                            // AFFiNE's usual grey is this app's usual connector colour.
                            let color = ink(element.get("stroke")).filter(|c| c != "#929292").unwrap_or_default();
                            let (from_side, to_side) = (attached_side(from_end), attached_side(to_end));
                            board.edges.push(BoardEdge { id: id.clone(), from, to, label, color, from_side, to_side });
                        }
                        continue;
                    }
                    // A connector not joining two cards is drawn as a line.
                    let point = |end: Option<&Value>| -> Option<(f64, f64)> {
                        let end = end?;
                        let at = end.get("position").and_then(Value::as_array).and_then(|p| Some((p.first()?.as_f64()?, p.get(1)?.as_f64()?)));
                        match end.get("id").and_then(Value::as_str) {
                            Some(id) => {
                                let r = bounds.get(id)?;
                                let (fx, fy) = at.unwrap_or((0.5, 0.5));
                                Some((r[0] + fx * r[2], r[1] + fy * r[3]))
                            }
                            None => at,
                        }
                    };
                    let (Some(a), Some(b)) = (point(from), point(to)) else { continue };
                    let Some(color) = ink(element.get("stroke")) else { continue };
                    let width = element.get("strokeWidth").and_then(Value::as_f64).unwrap_or(2.);
                    board.strokes.push(Stroke { id: id.clone(), points: vec![a, b], color, width });
                }
                // A mind map's branches join each node to its parent.
                "mindmap" => {
                    let Some(nodes) = element.get("children") else { continue };
                    let nodes = nodes.get("json").unwrap_or(nodes);
                    for (child, info) in nodes.as_object().into_iter().flatten() {
                        let Some(parent) = info.get("parent").and_then(Value::as_str) else { continue };
                        if let (Some((from, _)), Some((to, _))) = (cards.get(parent), cards.get(child.as_str())) {
                            let edge = format!("{id}-{child}");
                            board.edges.push(BoardEdge {
                                id: edge,
                                from: from.clone(),
                                to: to.clone(),
                                ..Default::default()
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        // A shape with no text stays only where a connector holds on to it.
        let joined: HashSet<&Id> = board.edges.iter().flat_map(|e| [&e.from, &e.to]).collect();
        let dropped: HashSet<Id> =
            shapes_without_text.into_iter().filter(|id| !joined.contains(id)).collect();
        board.nodes.retain(|n| !dropped.contains(&n.id));

        if !canvas_only {
            return None;
        }
        // The page's own card, where the document had no note for it.
        if !body_placed {
            board.nodes.push(card(BODY_NODE.to_owned(), NodeKind::Page, Some(page_id.clone()), String::new(), [0., 0., 480., 0.]));
        }
        Some(board)
    }
}

fn card(id: Id, kind: NodeKind, page_id: Option<Id>, text: String, rect: [f64; 4]) -> BoardNode {
    // Text cards grow to fit what they hold; page cards keep their height.
    let h = if kind == NodeKind::Text || page_id.is_some() && id == BODY_NODE { 0. } else { rect[3] };
    BoardNode { id, kind, page_id, text, x: rect[0], y: rect[1], w: rect[2].max(120.), h, color: None, scale: 1.0 }
}

/// The size an AFFiNE note is drawn at on the canvas. Its `xywh` is already
/// the size on the canvas, as a card's is, so nothing else changes.
fn note_scale(note: &Value) -> f64 {
    note.pointer("/props/edgeless/scale").and_then(Value::as_f64).map(clown_core::doc::clamp_scale).unwrap_or(1.0)
}

fn flavour(block: &Value) -> &str {
    block.get("flavour").and_then(Value::as_str).unwrap_or("")
}

fn block_id(block: &Value) -> String {
    block.get("id").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(crate::store::new_id)
}

/// Whether AFFiNE shows a block in page mode: every block but notes kept
/// to the canvas.
fn in_doc(block: &Value) -> bool {
    if flavour(block) != "affine:note" {
        return flavour(block) != "affine:surface";
    }
    let props = block.get("props");
    let mode = props.and_then(|p| p.get("displayMode")).and_then(Value::as_str);
    let hidden = props.and_then(|p| p.get("hidden")).and_then(Value::as_bool) == Some(true);
    mode != Some("edgeless") && !hidden
}

/// `[x,y,w,h]`, written as a string or as an array.
fn xywh(value: Option<&Value>) -> Option<[f64; 4]> {
    let value = value?;
    let parsed;
    let list = match value {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).ok()?;
            parsed.as_array()?
        }
        Value::Array(list) => list,
        _ => return None,
    };
    let n = |i: usize| list.get(i).and_then(Value::as_f64).filter(|v| v.is_finite());
    Some([n(0)?, n(1)?, n(2)?.max(0.), n(3)?.max(0.)])
}

/// A canvas colour as a pen colour: `#rrggbb`, or empty for the reader's
/// text colour (AFFiNE's black and white, which flip with the theme).
/// `None` for an invisible line.
fn ink(color: Option<&Value>) -> Option<String> {
    let Some(color) = color else { return Some(String::new()) };
    let name = match color {
        Value::String(name) => name.as_str(),
        Value::Object(by_theme) => {
            by_theme.get("light").or(by_theme.get("normal")).and_then(Value::as_str).unwrap_or("")
        }
        _ => "",
    };
    let name = name.trim().to_ascii_lowercase();
    if name.contains("transparent") {
        return None;
    }
    if let Some(hex) = name.strip_prefix('#') {
        let plain = hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit());
        let mono = matches!(hex, "000000" | "ffffff" | "000" | "fff");
        return Some(if plain && !mono { name.clone() } else { String::new() });
    }
    // AFFiNE's palette, by name: `--affine-palette-line-blue` and the like.
    const NAMED: [(&str, &str); 9] = [
        ("red", "#e5484d"),
        ("orange", "#f76b15"),
        ("yellow", "#ffc53d"),
        ("green", "#30a46c"),
        ("teal", "#12a594"),
        ("blue", "#0090ff"),
        ("purple", "#8e4ec6"),
        ("magenta", "#d6409f"),
        ("grey", "#8b8d98"),
    ];
    Some(NAMED.iter().find(|(key, _)| name.ends_with(key)).map(|(_, hex)| (*hex).to_owned()).unwrap_or_default())
}

/// The colour an AFFiNE colour names, as notes write it: AFFiNE names its
/// colours in CSS variables such as `var(--affine-text-highlight-orange)`.
fn tint_name(css: &str) -> Option<&'static str> {
    let css = css.to_ascii_lowercase();
    const NAMES: [(&str, &str); 11] = [
        ("red", "red"),
        ("pink", "red"),
        ("orange", "orange"),
        ("yellow", "yellow"),
        ("green", "green"),
        ("teal", "teal"),
        ("blue", "blue"),
        ("purple", "purple"),
        ("magenta", "purple"),
        ("grey", "grey"),
        ("gray", "grey"),
    ];
    NAMES.iter().find(|(key, _)| css.contains(key)).map(|(_, name)| *name)
}

fn children(block: &Value) -> &[Value] {
    block.get("children").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

fn quote(text: &str) -> String {
    text.split('\n').map(|line| if line.is_empty() { ">".to_owned() } else { format!("> {line}") }).collect::<Vec<_>>().join("\n")
}

fn indent_lines(text: &str, pad: &str) -> String {
    text.split('\n').map(|line| format!("{pad}{line}")).collect::<Vec<_>>().join("\n")
}

fn longest_run(text: &str, ch: char) -> usize {
    let mut best = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == ch { run + 1 } else { 0 };
        best = best.max(run);
    }
    best
}

/// Escapes what markdown would read as syntax in plain text.
fn escape(text: &str, out: &mut String) {
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let before = if i > 0 { Some(chars[i - 1]) } else { None };
        let after = chars.get(i + 1).copied();
        let escape = match c {
            '\\' | '*' | '`' | '[' => true,
            '_' => !(before.is_some_and(char::is_alphanumeric) && after.is_some_and(char::is_alphanumeric)),
            '~' => after == Some('~') || before == Some('~'),
            '<' => after.is_some_and(|a| a.is_ascii_alphabetic() || a == '/' || a == '!'),
            _ => false,
        };
        if escape {
            out.push('\\');
        }
        out.push(c);
    }
}

/// Keeps a paragraph that begins like a heading, list or quote a paragraph.
fn escape_line_start(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let trimmed = line.trim_start();
            let numbered = trimmed.split_once(". ").is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
            if trimmed.starts_with(['#', '>', '-', '+']) || numbered || trimmed.starts_with("---") {
                let at = line.len() - trimmed.len();
                format!("{}\\{}", &line[..at], &line[at..])
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn alt_text(text: &str) -> String {
    text.replace(['[', ']'], "").replace('\n', " ")
}

fn extension(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or("").trim() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        "video/mp4" => ".mp4",
        "video/webm" => ".webm",
        "video/quicktime" => ".mov",
        "application/pdf" => ".pdf",
        _ => "",
    }
}

/// The type of common files from their first bytes, for blobs stored
/// without one.
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG") {
        Some("image/png")
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() > 12 && &bytes[4..8] == b"ftyp" {
        Some("video/mp4")
    } else if bytes.starts_with(b"\x1A\x45\xDF\xA3") {
        Some("video/webm")
    } else if bytes.starts_with(b"%PDF") {
        Some("application/pdf")
    } else {
        None
    }
}

/// The side of its card an AFFiNE connector end is attached to, from where
/// on the card it holds on (`position`, as fractions of the card's size).
/// Empty when it is not on a side's middle, so that it faces the other card.
fn attached_side(end: Option<&Value>) -> String {
    let at = end.and_then(|end| end.get("position")).and_then(Value::as_array);
    let Some((x, y)) = at.and_then(|p| Some((p.first()?.as_f64()?, p.get(1)?.as_f64()?))) else { return String::new() };
    let middle = |v: f64| (v - 0.5).abs() < 0.05;
    match () {
        _ if x <= 0.01 && middle(y) => "left",
        _ if x >= 0.99 && middle(y) => "right",
        _ if y <= 0.01 && middle(x) => "top",
        _ if y >= 0.99 && middle(x) => "bottom",
        _ => "",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(ops: Value) -> Value {
        json!({ "$blocksuite:internal:text$": true, "delta": ops })
    }

    #[test]
    fn snapshot_blocks_become_markdown() {
        let store = std::sync::Arc::new(crate::store::Store::in_memory().unwrap());
        let dir = std::env::temp_dir().join(format!("clown-import-{}", crate::store::new_id()));
        let state = AppState {
            hub: std::sync::Arc::new(crate::hub::Hub::new(store.clone())),
            blobs: std::sync::Arc::new(crate::blobs::BlobStore::new(dir.clone(), 1 << 20).unwrap()),
            store,
            github: None,
        };
        let user = state.store.create_user("ann", "", "hash", true).unwrap();
        let org = state.store.create_org("Acme").unwrap();
        let root = json!({
            "flavour": "affine:page",
            "props": { "title": text(json!([{ "insert": "Plan" }])) },
            "children": [
                { "flavour": "affine:surface", "props": { "elements": {} }, "children": [] },
                { "flavour": "affine:note", "props": {}, "children": [
                    { "flavour": "affine:paragraph", "props": { "type": "h2", "text": text(json!([{ "insert": "Goals" }])) }, "children": [] },
                    { "flavour": "affine:paragraph", "props": { "type": "text", "text": text(json!([
                        { "insert": "Ship " }, { "insert": "fast ", "attributes": { "bold": true } },
                        { "insert": " ", "attributes": { "reference": { "type": "LinkedPage", "pageId": "other" } } },
                        { "insert": "x_y and a*b" }
                    ])) }, "children": [] },
                    { "flavour": "affine:list", "props": { "type": "todo", "checked": true, "text": text(json!([{ "insert": "done" }])) }, "children": [
                        { "flavour": "affine:list", "props": { "type": "bulleted", "text": text(json!([{ "insert": "nested" }])) }, "children": [] }
                    ] },
                    { "flavour": "affine:code", "props": { "language": "rust", "text": text(json!([{ "insert": "fn main() {}" }])) }, "children": [] },
                    { "flavour": "affine:divider", "props": {}, "children": [] }
                ] }
            ]
        });
        let links = HashMap::from([("other".to_owned(), ("p1".to_owned(), "Other".to_owned()))]);
        let mut uploaded = HashMap::new();
        let mut source = Source::Zip {
            archive: zip::ZipArchive::new({
                let path = dir.join("empty.zip");
                let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
                writer.start_file("x", zip::write::SimpleFileOptions::default()).unwrap();
                writer.finish().unwrap();
                File::open(&path).unwrap()
            })
            .unwrap(),
            assets: HashMap::new(),
        };
        let mut render = Render {
            links: &links,
            uploaded: &mut uploaded,
            source: &mut source,
            state: &state,
            user: &user,
            org: &org,
            files: 0,
            warnings: Vec::new(),
            title: "Plan".into(),
        };
        let markdown = render.document(&root);
        assert_eq!(
            markdown,
            "## Goals\n\nShip **fast** [Other](page:p1)x_y and a\\*b\n\n- [x] done\n  - nested\n\n```rust\nfn main() {}\n```\n\n---"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A canvas with a page note, a note only on the canvas, a shape, a
    /// connector between them, a loose connector and a drawing.
    #[test]
    fn a_canvas_becomes_a_whiteboard() {
        let store = std::sync::Arc::new(crate::store::Store::in_memory().unwrap());
        let dir = std::env::temp_dir().join(format!("clown-import-{}", crate::store::new_id()));
        let state = AppState {
            hub: std::sync::Arc::new(crate::hub::Hub::new(store.clone())),
            blobs: std::sync::Arc::new(crate::blobs::BlobStore::new(dir.clone(), 1 << 20).unwrap()),
            store,
            github: None,
        };
        let user = state.store.create_user("ann", "", "hash", true).unwrap();
        let org = state.store.create_org("Acme").unwrap();
        let para = |t: &str| json!({ "flavour": "affine:paragraph", "props": { "type": "text", "text": text(json!([{ "insert": t }])) }, "children": [] });
        let surface_text = |t: &str| json!({ "affine:surface:text": true, "delta": [{ "insert": t }] });
        let root = json!({
            "flavour": "affine:page",
            "props": { "title": text(json!([{ "insert": "Plan" }])) },
            "children": [
                { "id": "main", "flavour": "affine:note", "props": { "xywh": "[10,20,800,400]", "displayMode": "both" }, "children": [para("In the page"), {
                    "flavour": "affine:paragraph",
                    "props": { "type": "text", "text": text(json!([
                        { "insert": "hot", "attributes": { "color": "var(--affine-text-highlight-foreground-orange)", "background": "var(--affine-text-highlight-yellow)" } },
                        { "insert": " and " },
                        { "insert": " ", "attributes": { "latex": "x^2" } }
                    ])) },
                    "children": []
                }] },
                { "id": "side", "flavour": "affine:note", "props": { "xywh": "[-600,0,498,200]", "displayMode": "edgeless", "edgeless": { "scale": 1.5 } }, "children": [para("Only on the canvas")] },
                { "id": "surf", "flavour": "affine:surface", "props": { "elements": {
                    "s1": { "type": "shape", "xywh": "[900,0,200,44]", "text": surface_text("Idea") },
                    "s2": { "type": "shape", "xywh": "[900,300,200,44]" },
                    "c1": { "type": "connector", "source": { "id": "side", "position": [1, 0.5] }, "target": { "id": "main" }, "text": surface_text("leads to"), "stroke": "--affine-palette-line-red" },
                    "c2": { "type": "connector", "source": { "id": "s1", "position": [0.5, 1] }, "target": { "position": [1000, 600] }, "stroke": "--affine-palette-line-blue", "strokeWidth": 2 },
                    "b1": { "type": "brush", "xywh": "[0,500,20,20]", "points": [[0,0,0.5],[10,10,0.5],[20,20,0.5]], "color": { "dark": "#ffffff", "light": "#000000" }, "lineWidth": 4 }
                } }, "children": [] }
            ]
        });
        let links = HashMap::new();
        let mut uploaded = HashMap::new();
        let mut source = Source::Zip {
            archive: zip::ZipArchive::new({
                let path = dir.join("empty.zip");
                let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
                writer.start_file("x", zip::write::SimpleFileOptions::default()).unwrap();
                writer.finish().unwrap();
                File::open(&path).unwrap()
            })
            .unwrap(),
            assets: HashMap::new(),
        };
        let mut render = Render {
            links: &links,
            uploaded: &mut uploaded,
            source: &mut source,
            state: &state,
            user: &user,
            org: &org,
            files: 0,
            warnings: Vec::new(),
            title: "Plan".into(),
        };
        // Only the page's note is its text.
        assert_eq!(
            render.document(&root),
            "In the page\n\n<span style=\"color: orange; background: yellow\">hot</span> and $x^2$"
        );
        let board = render.board(&root, &"page1".to_owned()).expect("a whiteboard");

        let body = board.nodes.iter().find(|n| n.id == BODY_NODE).unwrap();
        assert_eq!((body.x, body.y, body.w, body.page_id.as_deref()), (10., 20., 800., Some("page1")));
        let side = board.nodes.iter().find(|n| n.id == "side").unwrap();
        assert_eq!((side.kind, side.text.as_str(), side.x), (NodeKind::Text, "Only on the canvas", -600.));
        assert_eq!((side.scale, body.scale), (1.5, 1.0));
        assert!(board.nodes.iter().any(|n| n.id == "s1" && n.text == "Idea"));
        // An empty shape nothing joins is left out.
        assert!(!board.nodes.iter().any(|n| n.id == "s2"));
        assert_eq!(board.edges.len(), 1);
        let edge = &board.edges[0];
        assert_eq!(
            (edge.from.as_str(), edge.to.as_str(), edge.label.as_str(), edge.color.as_str()),
            ("side", BODY_NODE, "leads to", "#e5484d")
        );
        // It holds on to the middle of the shape's right side; its other end
        // has no place given, so it faces the shape.
        assert_eq!((edge.from_side.as_str(), edge.to_side.as_str()), ("right", ""));
        // The loose connector is a line from the shape's bottom to its end.
        let line = board.strokes.iter().find(|s| s.id == "c2").unwrap();
        assert_eq!((line.points.clone(), line.color.as_str()), (vec![(1000., 44.), (1000., 600.)], "#0090ff"));
        // The drawing's points are placed on its box, in the reader's colour.
        let drawn = board.strokes.iter().find(|s| s.id == "b1").unwrap();
        assert_eq!((drawn.points[2], drawn.color.as_str()), ((20., 520.), ""));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dotted_props_nest() {
        let mut props = JsonMap::new();
        props.insert("rows.r1.order".into(), json!("a0"));
        props.insert("cells.r1:c1.text".into(), json!({ "delta": [{ "insert": "x" }] }));
        let nested = unflatten(props);
        assert_eq!(nested.pointer("/rows/r1/order"), Some(&json!("a0")));
        assert_eq!(nested.pointer("/cells/r1:c1/text/delta/0/insert"), Some(&json!("x")));
    }

    /// A small `.affine` backup written the way AFFiNE writes one: a root
    /// document listing pages, a page with blocks, a folder, and a blob.
    #[test]
    fn desktop_backups_import_with_folders_files_and_links() {
        use yrs::{ArrayPrelim, Any, MapPrelim, StateVector, TextPrelim};
        use yrs::types::Attrs;

        let encode = |doc: &Doc| doc.transact().encode_state_as_update_v1(&StateVector::default());
        // The root document.
        let root = Doc::new();
        {
            let meta = root.get_or_insert_map("meta");
            let mut txn = root.transact_mut();
            meta.insert(&mut txn, "name", "Team space");
            let pages = meta.insert(&mut txn, "pages", ArrayPrelim::default());
            for (id, title) in [("docA", "Alpha"), ("docB", "Beta"), ("docT", "Trashed")] {
                let mut entry = HashMap::new();
                entry.insert("id".to_owned(), Any::from(id));
                entry.insert("title".to_owned(), Any::from(title));
                entry.insert("createDate".to_owned(), Any::from(1_700_000_000_000f64));
                if id == "docT" {
                    entry.insert("trash".to_owned(), Any::from(true));
                }
                pages.push_back(&mut txn, Any::from(entry));
            }
        }
        // A page: title, a heading, bold text with a link to Beta, an image.
        let page = |title: &str, with_body: bool| {
            let doc = Doc::new();
            let blocks = doc.get_or_insert_map("blocks");
            let mut txn = doc.transact_mut();
            let add = |txn: &mut yrs::TransactionMut, id: &str, flavour: &str, children: &[&str]| -> MapRef {
                let block = blocks.insert(txn, id, MapPrelim::default());
                block.insert(txn, "sys:id", id);
                block.insert(txn, "sys:flavour", flavour);
                let list = block.insert(txn, "sys:children", ArrayPrelim::default());
                for child in children {
                    list.push_back(txn, *child);
                }
                block
            };
            let children: &[&str] = if with_body { &["note"] } else { &[] };
            let root = add(&mut txn, "root", "affine:page", children);
            root.insert(&mut txn, "prop:title", TextPrelim::new(title));
            if with_body {
                add(&mut txn, "note", "affine:note", &["h", "p", "img"]);
                let h = add(&mut txn, "h", "affine:paragraph", &[]);
                h.insert(&mut txn, "prop:type", "h1");
                h.insert(&mut txn, "prop:text", TextPrelim::new("Intro"));
                let p = add(&mut txn, "p", "affine:paragraph", &[]);
                p.insert(&mut txn, "prop:type", "text");
                let text = p.insert(&mut txn, "prop:text", TextPrelim::new("See "));
                let bold: Attrs = HashMap::from([("bold".into(), Any::from(true))]);
                text.insert_with_attributes(&mut txn, 4, "this", bold);
                let mut reference = HashMap::new();
                reference.insert("type".to_owned(), Any::from("LinkedPage"));
                reference.insert("pageId".to_owned(), Any::from("docB"));
                let link: Attrs = HashMap::from([("reference".into(), Any::from(reference))]);
                text.insert_with_attributes(&mut txn, 8, " ", link);
                let img = add(&mut txn, "img", "affine:image", &[]);
                img.insert(&mut txn, "prop:sourceId", "blob1");
                img.insert(&mut txn, "prop:caption", "A dot");
            }
            drop(txn);
            doc
        };
        let alpha = page("Alpha", true);
        let beta = page("Beta", false);
        // The sidebar's folders: "Projects" holding Beta.
        let folders = Doc::new();
        {
            let rows = [("f1", None, "folder", "Projects", "a0"), ("l1", Some("f1"), "doc", "docB", "a0")];
            for (id, parent, kind, data, index) in rows {
                let row = folders.get_or_insert_map(id);
                let mut txn = folders.transact_mut();
                row.insert(&mut txn, "id", id);
                if let Some(parent) = parent {
                    row.insert(&mut txn, "parentId", parent);
                }
                row.insert(&mut txn, "type", kind);
                row.insert(&mut txn, "data", data);
                row.insert(&mut txn, "index", index);
            }
        }

        let dir = std::env::temp_dir().join(format!("clown-affine-{}", crate::store::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("team.affine");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (space_id TEXT PRIMARY KEY);
                 CREATE TABLE snapshots (doc_id TEXT PRIMARY KEY, data BLOB, created_at INTEGER, updated_at INTEGER);
                 CREATE TABLE updates (doc_id TEXT, created_at INTEGER, data BLOB, PRIMARY KEY (doc_id, created_at));
                 CREATE TABLE blobs (key TEXT PRIMARY KEY, data BLOB, mime TEXT, size INTEGER, created_at INTEGER, deleted_at INTEGER);
                 INSERT INTO meta VALUES ('ws1');",
            )
            .unwrap();
            for (id, doc) in [("ws1", &root), ("docA", &alpha), ("docB", &beta), ("db$ws1$folders", &folders)] {
                conn.execute("INSERT INTO snapshots VALUES (?1, ?2, 0, 0)", rusqlite::params![id, encode(doc)]).unwrap();
            }
            let png = b"\x89PNG\r\n\x1a\nrest".to_vec();
            conn.execute("INSERT INTO blobs VALUES ('blob1', ?1, 'image/png', 12, 0, NULL)", [png]).unwrap();
        }

        // For trying the file in a running server.
        if let Ok(keep) = std::env::var("CLOWN_KEEP_AFFINE") {
            std::fs::copy(&path, keep).unwrap();
        }
        let store = std::sync::Arc::new(crate::store::Store::in_memory().unwrap());
        let state = AppState {
            hub: std::sync::Arc::new(crate::hub::Hub::new(store.clone())),
            blobs: std::sync::Arc::new(crate::blobs::BlobStore::new(dir.join("blobs"), 1 << 20).unwrap()),
            store,
            github: None,
        };
        let user = state.store.create_user("ann", "", "hash", true).unwrap();
        assert_eq!(read(&path).unwrap().name.as_deref(), Some("Team space"));
        let org = state.store.create_org("Team space").unwrap();
        let report = run(&state, &user, read(&path).unwrap(), &org, None).unwrap();
        assert_eq!((report.pages, report.files), (3, 1), "{:?}", report.warnings);

        let pages = state.store.pages(&org.id).unwrap();
        let by_title = |t: &str| pages.iter().find(|p| p.title == t).unwrap().clone();
        let (alpha, beta, folder) = (by_title("Alpha"), by_title("Beta"), by_title("Projects"));
        assert_eq!(beta.parent_id.as_deref(), Some(folder.id.as_str()), "documents go under their folder");
        assert_eq!(alpha.parent_id, None);
        assert!(!pages.iter().any(|p| p.title == "Trashed"), "trashed documents stay behind");
        let markdown = state.store.markdown(&alpha.id).unwrap();
        let blob = &state.store.blobs(&org.id).unwrap()[0];
        assert_eq!(blob.mime, "image/png");
        assert_eq!(
            markdown,
            format!("# Intro\n\nSee **this**[Beta](page:{})\n\n![A dot]({})", beta.id, blob.path())
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
