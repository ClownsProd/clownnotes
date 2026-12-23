//! Comments on pages: storage, who may do what, and the REST handlers. Any
//! member of the organization may comment, reply and resolve. People change
//! their own comments; owners and administrators may delete anyone's.

use axum::Json;
use axum::extract::{Path, State};
use clown_core::comments::*;
use clown_core::inbox::NoticeKind;
use clown_core::links::mentions;
use clown_core::proto::ServerMsg;
use clown_core::{Id, PageMeta, User, Viewer};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth::Auth;
use crate::error::{AppError, AppResult};
use crate::inbox::{seen_thread, tell_of_comment};
use crate::ops::require_page;
use crate::store::{Store, new_id, now_ms};

pub const SCHEMA: &str = "
-- What a comment thread is about is in `kind`: the `page`, a `text` of its
-- note (`start` and `end` are places in the document, `quote` its words) or a
-- `card` of its whiteboard (`node_id`). People are kept by id without a
-- foreign key: comments outlive their author's account. What an import
-- brought in was written by nobody here: the id is empty and the name in
-- `author_name` or `resolved_name`, columns added in `Store::init`.
CREATE TABLE IF NOT EXISTS comment_threads (
    id TEXT PRIMARY KEY,
    page_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    start TEXT NOT NULL DEFAULT '',
    end TEXT NOT NULL DEFAULT '',
    quote TEXT NOT NULL DEFAULT '',
    node_id TEXT NOT NULL DEFAULT '',
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    resolved_by TEXT,
    resolved_at INTEGER
);
CREATE INDEX IF NOT EXISTS comment_threads_page ON comment_threads(page_id, created_at);
CREATE TABLE IF NOT EXISTS comments (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL REFERENCES comment_threads(id) ON DELETE CASCADE,
    author_id TEXT NOT NULL,
    via_token TEXT,
    body TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    edited_at INTEGER
);
CREATE INDEX IF NOT EXISTS comments_thread ON comments(thread_id, created_at);
";

pub(crate) fn person(id: Id, name: Option<String>) -> Viewer {
    Viewer { id, name: name.unwrap_or_else(|| "Former member".to_owned()) }
}

/// Where a comment belongs and who wrote it.
struct Place {
    thread_id: Id,
    page_id: Id,
    author_id: Id,
}

impl Store {
    /// The name of an API token, for marking what was written with it.
    fn token_name(&self, token_id: &str) -> AppResult<Option<String>> {
        Ok(self.db().query_row("SELECT name FROM tokens WHERE id = ?1", [token_id], |r| r.get(0)).optional()?)
    }

    /// A page's threads, or just `only`, oldest first.
    pub(crate) fn threads(&self, page_id: &str, only: Option<&str>) -> AppResult<Vec<Thread>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT t.id, t.kind, t.start, t.end, t.quote, t.node_id, t.resolved_by,
                    COALESCE(u.display_name, t.resolved_name), t.resolved_at
             FROM comment_threads t LEFT JOIN users u ON u.id = t.resolved_by
             WHERE t.page_id = ?1 AND (?2 IS NULL OR t.id = ?2) ORDER BY t.created_at, t.rowid",
        )?;
        let mut threads = stmt
            .query_map(params![page_id, only], |row| {
                let anchor = match row.get::<_, String>(1)?.as_str() {
                    "text" => Anchor::Text { start: row.get(2)?, end: row.get(3)?, quote: row.get(4)? },
                    "card" => Anchor::Card { node: row.get(5)? },
                    _ => Anchor::Page,
                };
                let resolved_by = match row.get::<_, Option<Id>>(6)? {
                    Some(id) => Some(person(id, row.get(7)?)),
                    None => None,
                };
                Ok(Thread {
                    id: row.get(0)?,
                    page_id: page_id.to_owned(),
                    anchor,
                    resolved_by,
                    resolved_at: row.get(8)?,
                    comments: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, rusqlite::Error>>()?;
        let mut stmt = db.prepare(
            "SELECT c.id, c.author_id, COALESCE(u.display_name, c.author_name), c.via_token, c.body, c.created_at, c.edited_at
             FROM comments c LEFT JOIN users u ON u.id = c.author_id
             WHERE c.thread_id = ?1 ORDER BY c.created_at, c.rowid",
        )?;
        for thread in &mut threads {
            thread.comments = stmt
                .query_map([&thread.id], |row| {
                    Ok(Comment {
                        id: row.get(0)?,
                        author: person(row.get(1)?, row.get(2)?),
                        via_token: row.get(3)?,
                        body: row.get(4)?,
                        created_at: row.get(5)?,
                        edited_at: row.get(6)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
        }
        Ok(threads)
    }

    fn insert_comment(db: &Connection, thread_id: &str, author: &str, via: Option<&str>, body: &str) -> AppResult<()> {
        db.execute(
            "INSERT INTO comments (id, thread_id, author_id, via_token, body, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![new_id(), thread_id, author, via, body, now_ms()],
        )?;
        Ok(())
    }

    fn add_thread(&self, page_id: &str, new: &NewThread, author: &str, via: Option<&str>) -> AppResult<Id> {
        let empty = "";
        let (kind, start, end, quote, node) = match &new.anchor {
            Anchor::Page => ("page", empty, empty, empty, empty),
            Anchor::Text { start, end, quote } => ("text", start.as_str(), end.as_str(), quote.as_str(), empty),
            Anchor::Card { node } => ("card", empty, empty, empty, node.as_str()),
        };
        let id = new_id();
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO comment_threads (id, page_id, kind, start, end, quote, node_id, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![id, page_id, kind, start, end, quote, node, author, now_ms()],
        )?;
        Self::insert_comment(&tx, &id, author, via, &new.body)?;
        tx.commit()?;
        Ok(id)
    }

    /// Adds a reply. A resolved thread someone writes in is open again.
    fn add_reply(&self, thread_id: &str, author: &str, via: Option<&str>, body: &str) -> AppResult<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        Self::insert_comment(&tx, thread_id, author, via, body)?;
        tx.execute("UPDATE comment_threads SET resolved_by = NULL, resolved_at = NULL WHERE id = ?1", [thread_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Adds a thread from an export, its people by name only: whoever made
    /// the file could have put anything there.
    fn add_copied(&self, page_id: &str, copied: &CopiedThread, by: &str) -> AppResult<()> {
        let thread = &copied.thread;
        let empty = String::new();
        let (kind, start, end, quote, node) = match &thread.anchor {
            Anchor::Page => ("page", &empty, &empty, &empty, &empty),
            Anchor::Text { start, end, quote } => ("text", start, end, quote, &empty),
            Anchor::Card { node } => ("card", &empty, &empty, &empty, node),
        };
        let id = new_id();
        let mut db = self.db();
        let tx = db.transaction()?;
        let resolved = thread.resolved_at.map(|at| (at, thread.resolved_by.as_ref().map_or("Someone", |who| who.name.as_str())));
        tx.execute(
            "INSERT INTO comment_threads (id, page_id, kind, start, end, quote, node_id, created_by, created_at,
                                          resolved_by, resolved_at, resolved_name)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                id,
                page_id,
                kind,
                start,
                end,
                quote,
                node,
                by,
                thread.comments[0].created_at,
                resolved.map(|_| ""),
                resolved.map(|(at, _)| at),
                resolved.map(|(_, name)| name),
            ],
        )?;
        for comment in &thread.comments {
            tx.execute(
                "INSERT INTO comments (id, thread_id, author_id, author_name, via_token, body, created_at, edited_at)
                 VALUES (?1, ?2, '', ?3, 'import', ?4, ?5, ?6)",
                params![new_id(), id, comment.author.name, comment.body, comment.created_at, comment.edited_at],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn page_of_thread(&self, thread_id: &str) -> AppResult<Id> {
        self.db()
            .query_row("SELECT page_id FROM comment_threads WHERE id = ?1", [thread_id], |r| r.get(0))
            .optional()?
            .ok_or(AppError::NotFound("comment"))
    }

    fn place_of_comment(&self, comment_id: &str) -> AppResult<Place> {
        self.db()
            .query_row(
                "SELECT t.id, t.page_id, c.author_id FROM comments c JOIN comment_threads t ON t.id = c.thread_id
                 WHERE c.id = ?1",
                [comment_id],
                |r| Ok(Place { thread_id: r.get(0)?, page_id: r.get(1)?, author_id: r.get(2)? }),
            )
            .optional()?
            .ok_or(AppError::NotFound("comment"))
    }

    fn set_comment(&self, comment_id: &str, body: &str) -> AppResult<()> {
        self.db().execute(
            "UPDATE comments SET body = ?2, edited_at = ?3 WHERE id = ?1 AND body <> ?2",
            params![comment_id, body, now_ms()],
        )?;
        Ok(())
    }

    /// Deletes a comment, and its thread when it was the last one there.
    fn delete_comment(&self, comment_id: &str, thread_id: &str) -> AppResult<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM comments WHERE id = ?1", [comment_id])?;
        tx.execute(
            "DELETE FROM comment_threads WHERE id = ?1 AND NOT EXISTS(SELECT 1 FROM comments WHERE thread_id = ?1)",
            [thread_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn set_resolved(&self, thread_id: &str, by: Option<&str>) -> AppResult<()> {
        self.db().execute(
            "UPDATE comment_threads SET resolved_by = ?2, resolved_at = ?3, resolved_name = NULL WHERE id = ?1",
            params![thread_id, by, by.map(|_| now_ms())],
        )?;
        Ok(())
    }
}

// ---- Export and import ----

/// A thread as an export keeps it. A place in the document means nothing in
/// another one, so for a piece of text its words are kept as they are now,
/// and which of the places with those words it is.
#[derive(Serialize, Deserialize)]
pub struct CopiedThread {
    #[serde(flatten)]
    pub thread: Thread,
    #[serde(default)]
    pub nth: Option<usize>,
}

/// A page's comments, for its exact copy in an export.
pub fn copy_out(state: &AppState, page: &PageMeta) -> AppResult<Vec<CopiedThread>> {
    let threads = state.store.threads(&page.id, None)?;
    if threads.is_empty() {
        return Ok(Vec::new());
    }
    state.hub.read(page, |doc| {
        let (text, places) = (doc.text(), doc.places());
        let copy = |mut thread: Thread| {
            let mut nth = None;
            if let Anchor::Text { start, end, quote } = &mut thread.anchor {
                if let Some(range) = places.find_text(start, end, quote) {
                    *quote = cut(&text[range.clone()], MAX_QUOTE).to_owned();
                    nth = Some(text.match_indices(quote.as_str()).take_while(|(at, _)| *at < range.start).count());
                }
                (*start, *end) = Default::default();
            }
            CopiedThread { thread, nth }
        };
        threads.into_iter().map(copy).collect()
    })
}

/// Puts an export's comments on the page made from it; `rewrite` points
/// links at what they lead to here.
pub fn copy_in(
    state: &AppState,
    user: &User,
    page: &PageMeta,
    copied: Vec<CopiedThread>,
    rewrite: impl Fn(&str) -> String,
) -> AppResult<()> {
    for mut copy in copied {
        let thread = &mut copy.thread;
        for comment in &mut thread.comments {
            comment.body = rewrite(&comment.body);
            comment.author.name = cut(comment.author.name.trim(), 100).to_owned();
        }
        thread.comments.retain(|comment| clean(&comment.body).is_ok());
        if thread.comments.is_empty() {
            continue;
        }
        if let Anchor::Text { start, end, quote } = &mut thread.anchor {
            *quote = cut(&rewrite(quote), MAX_QUOTE).to_owned();
            let found = state.hub.read(page, |doc| {
                let text = doc.text();
                let at = text.match_indices(quote.as_str()).nth(copy.nth?)?.0;
                doc.anchor_text(at..at + quote.len())
            })?;
            // Without a place it is looked for by its words.
            (*start, *end) = found.unwrap_or_default();
        }
        state.store.add_copied(&page.id, &copy, &user.id)?;
    }
    Ok(())
}

/// The first `chars` characters of `text`.
fn cut(text: &str, chars: usize) -> &str {
    text.char_indices().nth(chars).map_or(text, |(end, _)| &text[..end])
}

// ---- What people may do ----

fn clean(body: &str) -> AppResult<String> {
    let body = body.trim();
    if body.is_empty() {
        return Err(AppError::bad("a comment cannot be empty"));
    }
    if body.len() > MAX_COMMENT {
        return Err(AppError::bad("this comment is too long"));
    }
    Ok(body.to_owned())
}

fn changed(state: &AppState, org_id: &str, page_id: &str) {
    state.hub.notify(org_id, ServerMsg::CommentsChanged { page: page_id.to_owned() });
}

pub fn list(state: &AppState, user: &User, page_id: &str) -> AppResult<PageThreads> {
    let page = require_page(state, user, page_id)?;
    Ok(PageThreads {
        threads: state.store.threads(page_id, None)?,
        can_delete: state.store.is_org_owner(user, &page.org_id)?,
    })
}

/// One thread, as it is after a change.
fn thread(state: &AppState, page_id: &str, thread_id: &str) -> AppResult<Thread> {
    state.store.threads(page_id, Some(thread_id))?.pop().ok_or(AppError::NotFound("comment"))
}

/// `via` is the name of the API token used, if one is.
pub fn start(state: &AppState, user: &User, via: Option<&str>, page_id: &str, mut new: NewThread) -> AppResult<Thread> {
    let page = require_page(state, user, page_id)?;
    new.body = clean(&new.body)?;
    match &mut new.anchor {
        Anchor::Page => {}
        Anchor::Text { start, end, quote } => {
            if start.len() > 400 || end.len() > 400 || quote.trim().is_empty() {
                return Err(AppError::bad("this is not a piece of the page's text"));
            }
            quote.truncate(cut(quote, MAX_QUOTE).len());
        }
        Anchor::Card { node } => {
            if node.is_empty() || node.len() > 100 {
                return Err(AppError::bad("this is not a card of the page's whiteboard"));
            }
        }
    }
    let id = state.store.add_thread(page_id, &new, &user.id, via)?;
    changed(state, &page.org_id, page_id);
    let thread = thread(state, page_id, &id)?;
    let creator = state.store.page_creator(page_id)?;
    tell(state, user, &page, &thread, creator.as_slice(), NoticeKind::Comment)?;
    Ok(thread)
}

/// Tells people about the last comment of a thread: those it names, and
/// `others` for `reason`.
fn tell(
    state: &AppState,
    user: &User,
    page: &PageMeta,
    thread: &Thread,
    others: &[Id],
    reason: NoticeKind,
) -> AppResult<()> {
    let Some(comment) = thread.comments.last() else { return Ok(()) };
    let place = (comment.id.as_str(), thread.id.as_str());
    tell_of_comment(state, page, place, user, &named(&comment.body), others, reason)
}

fn named(body: &str) -> Vec<Id> {
    mentions(body).into_iter().map(|(id, _)| id).collect()
}

pub fn reply(state: &AppState, user: &User, via: Option<&str>, thread_id: &str, body: &str) -> AppResult<Thread> {
    let page = require_page(state, user, &state.store.page_of_thread(thread_id)?)?;
    state.store.add_reply(thread_id, &user.id, via, &clean(body)?)?;
    changed(state, &page.org_id, &page.id);
    seen_thread(state, user, thread_id)?;
    let thread = thread(state, &page.id, thread_id)?;
    let authors: Vec<Id> = thread.comments.iter().map(|comment| comment.author.id.clone()).collect();
    tell(state, user, &page, &thread, &authors, NoticeKind::Reply)?;
    Ok(thread)
}

pub fn resolve(state: &AppState, user: &User, thread_id: &str, resolved: bool) -> AppResult<Thread> {
    let page = require_page(state, user, &state.store.page_of_thread(thread_id)?)?;
    state.store.set_resolved(thread_id, resolved.then_some(user.id.as_str()))?;
    seen_thread(state, user, thread_id)?;
    changed(state, &page.org_id, &page.id);
    thread(state, &page.id, thread_id)
}

fn edit(state: &AppState, user: &User, comment_id: &str, body: &str) -> AppResult<Thread> {
    let place = state.store.place_of_comment(comment_id)?;
    let page = require_page(state, user, &place.page_id)?;
    if place.author_id != user.id {
        return Err(AppError::Forbidden);
    }
    let before = thread(state, &page.id, &place.thread_id)?;
    let old = before.comments.iter().find(|comment| comment.id == comment_id).map_or("", |c| c.body.as_str());
    let body = clean(body)?;
    state.store.set_comment(comment_id, &body)?;
    changed(state, &page.org_id, &page.id);
    // Only those the new text names and the old did not.
    let known = named(old);
    let new: Vec<Id> = named(&body).into_iter().filter(|id| !known.contains(id)).collect();
    tell_of_comment(state, &page, (comment_id, &place.thread_id), user, &new, &[], NoticeKind::Mention)?;
    thread(state, &page.id, &place.thread_id)
}

fn delete(state: &AppState, user: &User, comment_id: &str) -> AppResult<()> {
    let place = state.store.place_of_comment(comment_id)?;
    let page = require_page(state, user, &place.page_id)?;
    if place.author_id != user.id && !state.store.is_org_owner(user, &page.org_id)? {
        return Err(AppError::Forbidden);
    }
    state.store.delete_comment(comment_id, &place.thread_id)?;
    changed(state, &page.org_id, &page.id);
    Ok(())
}

// ---- REST ----

/// The token's name when the request came with an API token.
pub fn via(state: &AppState, auth: &Auth) -> AppResult<Option<String>> {
    if auth.is_key { state.store.token_name(&auth.token_id) } else { Ok(None) }
}

pub async fn list_handler(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<PageThreads>> {
    Ok(Json(list(&state, &auth.user, &id)?))
}

pub async fn start_handler(
    State(state): State<AppState>,
    auth: Auth,
    Path(id): Path<Id>,
    Json(req): Json<NewThread>,
) -> AppResult<Json<Thread>> {
    let via = via(&state, &auth)?;
    Ok(Json(start(&state, &auth.user, via.as_deref(), &id, req)?))
}

pub async fn reply_handler(
    State(state): State<AppState>,
    auth: Auth,
    Path(id): Path<Id>,
    Json(req): Json<CommentBody>,
) -> AppResult<Json<Thread>> {
    let via = via(&state, &auth)?;
    Ok(Json(reply(&state, &auth.user, via.as_deref(), &id, &req.body)?))
}

pub async fn resolve_handler(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<Thread>> {
    Ok(Json(resolve(&state, &auth.user, &id, true)?))
}

pub async fn reopen_handler(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<Thread>> {
    Ok(Json(resolve(&state, &auth.user, &id, false)?))
}

pub async fn edit_handler(
    State(state): State<AppState>,
    auth: Auth,
    Path(id): Path<Id>,
    Json(req): Json<CommentBody>,
) -> AppResult<Json<Thread>> {
    Ok(Json(edit(&state, &auth.user, &id, &req.body)?))
}

pub async fn delete_handler(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<()> {
    delete(&state, &auth.user, &id)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::hub::Hub;

    pub(crate) struct Setup {
        pub state: AppState,
        /// Owner, member, member, someone from elsewhere.
        pub people: [User; 4],
        /// Made by the second of them.
        pub page: Id,
        pub org: Id,
    }

    pub(crate) fn setup() -> Setup {
        let store = Arc::new(Store::in_memory().unwrap());
        // The first account must be an administrator nobody here is.
        store.create_user("root", "", "hash", true).unwrap();
        let people = ["olga", "ann", "bob", "eve"].map(|name| store.create_user(name, "", "hash", false).unwrap());
        let org = store.create_org("Acme").unwrap().id;
        store.add_member(&org, &people[0].id, "owner").unwrap();
        store.add_member(&org, &people[1].id, "member").unwrap();
        store.add_member(&org, &people[2].id, "member").unwrap();
        let page = store.create_page(&org, None, "Plan", &people[1].id).unwrap().id;
        let dir = std::env::temp_dir().join(format!("clown-comments-{}", new_id()));
        let state = AppState {
            hub: Arc::new(Hub::new(store.clone())),
            blobs: Arc::new(crate::blobs::BlobStore::new(dir, 1 << 20).unwrap()),
            github: None,
            store,
        };
        Setup { state, people, page, org }
    }

    pub(crate) fn about_page(body: &str) -> NewThread {
        NewThread { anchor: Anchor::Page, body: body.into() }
    }

    #[test]
    fn threads_are_written_answered_resolved_and_deleted() {
        let Setup { state, people: [olga, ann, bob, _], page, org } = setup();
        let mut events = state.hub.events.subscribe();
        let anchor = Anchor::Text { start: "a".into(), end: "b".into(), quote: "ship ".repeat(500) };
        let first = start(&state, &ann, None, &page, NewThread { anchor, body: "  Is this right? ".into() }).unwrap();
        assert!(matches!(&events.try_recv().unwrap().msg, ServerMsg::CommentsChanged { page: p } if *p == page));
        assert_eq!(first.comments[0].body, "Is this right?");
        assert!(matches!(&first.anchor, Anchor::Text { quote, .. } if quote.chars().count() == MAX_QUOTE));

        let answered = reply(&state, &bob, Some("helper"), &first.id, "Yes").unwrap();
        assert_eq!(answered.comments.len(), 2);
        assert_eq!(answered.comments[1].via_token.as_deref(), Some("helper"));
        assert_eq!(answered.comments[1].author.name, "bob");
        let done = resolve(&state, &bob, &first.id, true).unwrap();
        assert_eq!(done.resolved_by.unwrap().id, bob.id);
        // Writing in it opens it again.
        assert_eq!(reply(&state, &ann, None, &first.id, "Wait").unwrap().resolved_at, None);

        // Only the author changes a comment; owners may delete it.
        let (mine, theirs) = (&answered.comments[0].id, &answered.comments[1].id);
        assert!(matches!(edit(&state, &olga, mine, "No"), Err(AppError::Forbidden)));
        let edited = edit(&state, &ann, mine, "Is it?").unwrap();
        assert_eq!(edited.comments[0].body, "Is it?");
        assert!(edited.comments[0].edited_at.is_some());
        assert!(matches!(delete(&state, &ann, theirs), Err(AppError::Forbidden)));
        delete(&state, &olga, theirs).unwrap();
        assert!(list(&state, &olga, &page).unwrap().can_delete);
        assert!(!list(&state, &ann, &page).unwrap().can_delete);

        // A deleted account's comments stay; the last comment takes the thread along.
        state.store.delete_user(&ann.id).unwrap();
        let left = list(&state, &bob, &page).unwrap().threads;
        assert_eq!(left[0].comments.len(), 2);
        assert_eq!(left[0].comments[0].author.name, "Former member");
        for comment in &left[0].comments {
            delete(&state, &olga, &comment.id).unwrap();
        }
        assert!(list(&state, &bob, &page).unwrap().threads.is_empty());
        let _ = org;
    }

    #[test]
    fn comments_are_for_those_who_can_open_the_page() {
        let Setup { state, people: [olga, ann, _, eve], page, org } = setup();
        let thread = start(&state, &ann, None, &page, about_page("Hello")).unwrap();
        let comment = &thread.comments[0].id;
        assert!(matches!(list(&state, &eve, &page), Err(AppError::Forbidden)));
        assert!(matches!(start(&state, &eve, None, &page, about_page("Hi")), Err(AppError::Forbidden)));
        assert!(matches!(reply(&state, &eve, None, &thread.id, "Hi"), Err(AppError::Forbidden)));
        assert!(matches!(resolve(&state, &eve, &thread.id, true), Err(AppError::Forbidden)));
        assert!(matches!(delete(&state, &eve, comment), Err(AppError::Forbidden)));
        // A token of Ann's limited to another organization does not reach them.
        let limited = User { key_orgs: Some(vec!["other".into()]), ..ann.clone() };
        assert!(list(&state, &limited, &page).is_err());
        assert!(delete(&state, &limited, comment).is_err());
        // Someone who left cannot change what they wrote.
        state.store.remove_member(&org, &ann.id).unwrap();
        assert!(matches!(edit(&state, &ann, comment, "Bye"), Err(AppError::Forbidden)));

        assert!(start(&state, &olga, None, &page, about_page("  ")).is_err());
        assert!(start(&state, &olga, None, &page, about_page(&"x".repeat(MAX_COMMENT + 1))).is_err());
        assert!(matches!(reply(&state, &olga, None, "nope", "Hi"), Err(AppError::NotFound(_))));
        // In the trash a page has no comments to open; restored, it has them again.
        state.store.trash_page(&page).unwrap();
        assert!(matches!(list(&state, &olga, &page), Err(AppError::NotFound(_))));
        state.store.restore_page(&page).unwrap();
        assert_eq!(list(&state, &olga, &page).unwrap().threads.len(), 1);
    }
}
