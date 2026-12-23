//! The inbox: what people are told about, kept until they have seen it.
//!
//! Nobody is told of what they did themselves, or of a page they cannot
//! open. While a person has not looked at one notice, more of the same (the
//! next reply in a thread, say) renews it instead of adding another.

use axum::Json;
use axum::extract::{Path, State};
use clown_core::inbox::*;
use clown_core::links::mention_line;
use clown_core::tasks::last_for;
use clown_core::{Id, PageMeta, User, Viewer};
use rusqlite::params;

use crate::AppState;
use crate::auth::Auth;
use crate::comments::person;
use crate::error::AppResult;
use crate::ops::require_org;
use crate::store::{Store, new_id, now_ms};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS notifications (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    page_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    thread_id TEXT REFERENCES comment_threads(id) ON DELETE CASCADE,
    comment_id TEXT REFERENCES comments(id) ON DELETE CASCADE,
    actor_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    read_at INTEGER
);
CREATE INDEX IF NOT EXISTS notifications_user ON notifications(user_id, created_at);
CREATE INDEX IF NOT EXISTS notifications_thread ON notifications(thread_id);
CREATE INDEX IF NOT EXISTS notifications_comment ON notifications(comment_id);
";

/// How many notices the inbox lists.
const LISTED: usize = 100;

/// A mention that is cut and pasted elsewhere in a note, or undone and
/// redone, is not news again within this time.
const SAME_MENTION_MS: i64 = 10 * 60 * 1000;

fn kind_name(kind: NoticeKind) -> &'static str {
    match kind {
        NoticeKind::Mention => "mention",
        NoticeKind::Task => "task",
        NoticeKind::Reply => "reply",
        NoticeKind::Comment => "comment",
    }
}

/// Something to tell a person.
pub struct News<'a> {
    pub kind: NoticeKind,
    pub page_id: &'a str,
    /// The comment it is about and its thread; none for a mention in a note.
    pub comment: Option<(&'a str, &'a str)>,
    pub actor: &'a str,
}

impl Store {
    /// Puts `news` in a person's inbox. Returns whether it is new to them.
    pub fn tell(&self, user_id: &str, news: &News) -> AppResult<bool> {
        if user_id == news.actor {
            return Ok(false);
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        let may_open: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM users u JOIN pages p ON p.id = ?2
                WHERE u.id = ?1 AND u.disabled = 0 AND (u.is_admin = 1 OR EXISTS(
                    SELECT 1 FROM org_members m WHERE m.org_id = p.org_id AND m.user_id = u.id)))",
            [user_id, news.page_id],
            |r| r.get(0),
        )?;
        if !may_open {
            return Ok(false);
        }
        let now = now_ms();
        let kind = kind_name(news.kind);
        let (comment, thread) = news.comment.unzip();
        if thread.is_none() {
            // Another task from the same person, though, is another task.
            let same_for = if news.kind == NoticeKind::Task { 0 } else { SAME_MENTION_MS };
            let known: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM notifications
                    WHERE user_id = ?1 AND kind = ?2 AND page_id = ?3 AND thread_id IS NULL
                      AND (read_at IS NULL OR (actor_id = ?4 AND created_at > ?5)))",
                params![user_id, kind, news.page_id, news.actor, now - same_for],
                |r| r.get(0),
            )?;
            if known {
                return Ok(false);
            }
        }
        let renewed = tx.execute(
            "UPDATE notifications SET comment_id = ?4, actor_id = ?5, created_at = ?6
             WHERE user_id = ?1 AND kind = ?2 AND thread_id = ?3 AND read_at IS NULL",
            params![user_id, kind, thread, comment, news.actor, now],
        )?;
        if renewed == 0 {
            tx.execute(
                "INSERT INTO notifications (id, user_id, kind, page_id, thread_id, comment_id, actor_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![new_id(), user_id, kind, news.page_id, thread, comment, news.actor, now],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// What a person was told, without pages in the trash or in
    /// organizations they (or their token) no longer reach.
    fn notices(&self, user: &User) -> AppResult<Vec<Notice>> {
        let reachable: Vec<Id> = self.orgs_for(user)?.into_iter().map(|org| org.id).collect();
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT n.id, n.kind, n.actor_id, u.display_name, p.org_id, p.id, p.title, n.thread_id, c.body,
                    n.created_at, n.read_at IS NOT NULL
             FROM notifications n JOIN pages p ON p.id = n.page_id
             LEFT JOIN users u ON u.id = n.actor_id LEFT JOIN comments c ON c.id = n.comment_id
             WHERE n.user_id = ?1 AND p.deleted_at IS NULL ORDER BY n.created_at DESC, n.rowid DESC",
        )?;
        let mut rows = stmt.query([&user.id])?;
        let mut notices = Vec::new();
        while let Some(row) = rows.next()? {
            let org_id: Id = row.get(4)?;
            if !reachable.contains(&org_id) {
                continue;
            }
            let kind = match row.get::<_, String>(1)?.as_str() {
                "task" => NoticeKind::Task,
                "reply" => NoticeKind::Reply,
                "comment" => NoticeKind::Comment,
                _ => NoticeKind::Mention,
            };
            notices.push(Notice {
                id: row.get(0)?,
                kind,
                actor: person(row.get(2)?, row.get(3)?),
                org_id,
                page_id: row.get(5)?,
                page_title: row.get(6)?,
                thread_id: row.get(7)?,
                text: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
                created_at: row.get(9)?,
                read: row.get(10)?,
            });
        }
        // Where a note or a card names them, as it reads now.
        let mut texts = db.prepare(
            "SELECT markdown FROM pages WHERE id = ?1 UNION ALL SELECT text FROM board_nodes WHERE board_id = ?1",
        )?;
        for notice in notices.iter_mut().take(LISTED).filter(|notice| notice.thread_id.is_none()) {
            let found = texts.query_map([&notice.page_id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            notice.text = match notice.kind {
                NoticeKind::Task => found.iter().find_map(|text| last_for(text, &user.id)).map(|task| task.text),
                _ => found.iter().find_map(|text| mention_line(text, &user.id)).map(str::to_owned),
            }
            .unwrap_or_default();
        }
        Ok(notices)
    }

    /// Returns whether anything was unread.
    pub fn read_notices(&self, user_id: &str, what: &ReadNotices) -> AppResult<bool> {
        let db = self.db();
        let now = now_ms();
        if what.all {
            let sql = "UPDATE notifications SET read_at = ?2 WHERE user_id = ?1 AND read_at IS NULL";
            return Ok(db.execute(sql, params![user_id, now])? > 0);
        }
        let mut stmt =
            db.prepare("UPDATE notifications SET read_at = ?3 WHERE user_id = ?1 AND id = ?2 AND read_at IS NULL")?;
        let mut changed = 0;
        for id in &what.ids {
            changed += stmt.execute(params![user_id, id, now])?;
        }
        Ok(changed > 0)
    }

    /// Someone who writes in a thread, or resolves it, has seen it.
    fn read_thread(&self, user_id: &str, thread_id: &str) -> AppResult<bool> {
        let sql = "UPDATE notifications SET read_at = ?3 WHERE user_id = ?1 AND thread_id = ?2 AND read_at IS NULL";
        Ok(self.db().execute(sql, params![user_id, thread_id, now_ms()])? > 0)
    }

    pub fn page_creator(&self, page_id: &str) -> AppResult<Option<Id>> {
        Ok(self.db().query_row("SELECT created_by FROM pages WHERE id = ?1", [page_id], |r| r.get(0))?)
    }

    /// Who can open an organization's pages, and so can be named there: its
    /// members and the administrators.
    pub fn people(&self, org_id: &str) -> AppResult<Vec<Viewer>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id, display_name FROM users u WHERE disabled = 0 AND (is_admin = 1 OR EXISTS(
                SELECT 1 FROM org_members m WHERE m.org_id = ?1 AND m.user_id = u.id))
             ORDER BY display_name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([org_id], |r| Ok(Viewer { id: r.get(0)?, name: r.get(1)? }))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

/// Tells people about a comment: `named` in it, and `others` whom it
/// concerns for `reason`. Each is told once.
pub fn tell_of_comment(
    state: &AppState,
    page: &PageMeta,
    (comment, thread): (&str, &str),
    actor: &User,
    named: &[Id],
    others: &[Id],
    reason: NoticeKind,
) -> AppResult<()> {
    let mut told: Vec<&Id> = Vec::new();
    let named = named.iter().map(|id| (id, NoticeKind::Mention));
    for (id, kind) in named.chain(others.iter().map(|id| (id, reason))) {
        if told.contains(&id) {
            continue;
        }
        told.push(id);
        let news = News { kind, page_id: &page.id, comment: Some((comment, thread)), actor: &actor.id };
        if state.store.tell(id, &news)? {
            state.hub.inbox_changed(id);
        }
    }
    Ok(())
}

pub fn seen_thread(state: &AppState, user: &User, thread_id: &str) -> AppResult<()> {
    if state.store.read_thread(&user.id, thread_id)? {
        state.hub.inbox_changed(&user.id);
    }
    Ok(())
}

pub fn list(state: &AppState, user: &User) -> AppResult<Inbox> {
    let mut notices = state.store.notices(user)?;
    let unread = notices.iter().filter(|notice| !notice.read).count();
    notices.truncate(LISTED);
    Ok(Inbox { notices, unread })
}

pub async fn list_handler(State(state): State<AppState>, auth: Auth) -> AppResult<Json<Inbox>> {
    Ok(Json(list(&state, &auth.user)?))
}

pub async fn read_handler(State(state): State<AppState>, auth: Auth, Json(req): Json<ReadNotices>) -> AppResult<()> {
    if state.store.read_notices(&auth.user.id, &req)? {
        state.hub.inbox_changed(&auth.user.id);
    }
    Ok(())
}

pub async fn people_handler(
    State(state): State<AppState>,
    auth: Auth,
    Path(org): Path<Id>,
) -> AppResult<Json<Vec<Viewer>>> {
    require_org(&state, &auth.user, &org)?;
    Ok(Json(state.store.people(&org)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comments::tests::{Setup, about_page, setup};
    use crate::comments::{reply, resolve, start};

    fn told(state: &AppState, user: &User) -> Vec<(NoticeKind, bool, String)> {
        list(state, user).unwrap().notices.into_iter().map(|n| (n.kind, n.read, n.text)).collect()
    }

    fn at(user: &User) -> String {
        format!("[@{}](user:{})", user.display_name, user.id)
    }

    #[test]
    fn an_edit_that_names_someone_tells_them() {
        let Setup { state, people: [olga, ann, bob, eve], page, org } = setup();
        let mut changed = state.hub.inboxes.subscribe();
        let meta = state.store.page(&page).unwrap();
        let write = |by: &User, text: String| state.hub.edit(&meta, &by.id, |doc| doc.set_text(&text).map(|_| ())).unwrap();

        // Ann names Bob, herself, someone from elsewhere and nobody at all.
        let line = format!("Ask {}, {}, {} and [@X](user:nobody)", at(&bob), at(&ann), at(&eve));
        write(&ann, format!("# Plan\n\n{line}\n"));
        assert_eq!(told(&state, &bob), [(NoticeKind::Mention, false, line.clone())]);
        assert_eq!(changed.try_recv().unwrap(), bob.id);
        assert!(changed.try_recv().is_err());
        assert!(told(&state, &ann).is_empty() && told(&state, &eve).is_empty());

        // More edits, and naming him again, tell him nothing new.
        write(&ann, format!("{line} soon"));
        write(&ann, "Nobody".into());
        assert_eq!(told(&state, &bob), [(NoticeKind::Mention, false, String::new())]);
        write(&olga, format!("{line} soon"));
        assert_eq!(told(&state, &bob).len(), 1);

        // Read, and pasted elsewhere by the same person: still the same one.
        let id = list(&state, &bob).unwrap().notices[0].id.clone();
        state.store.read_notices(&ann.id, &ReadNotices { ids: vec![id.clone()], all: false }).unwrap();
        assert_eq!(list(&state, &bob).unwrap().unread, 1);
        assert!(state.store.read_notices(&bob.id, &ReadNotices { ids: vec![id], all: false }).unwrap());
        write(&ann, "Nobody".into());
        write(&ann, line.clone());
        assert_eq!(list(&state, &bob).unwrap().unread, 0);
        write(&ann, "Nobody".into());
        write(&olga, line.clone());
        assert_eq!(list(&state, &bob).unwrap().unread, 1);

        // Brought in from elsewhere, or rolled back to: nobody was named just now.
        let other = state.store.create_page(&org, None, "Imported", &ann.id).unwrap();
        state.hub.fill(&other, &ann.id, |doc| doc.set_text(&line).map(|_| ())).unwrap();
        state.hub.edit(&other, &ann.id, |doc| doc.set_text(&format!("{line}!")).map(|_| ())).unwrap();
        assert_eq!(list(&state, &bob).unwrap().unread, 1);

        // Out of the organization, or with the page in the trash, there is nothing.
        state.store.trash_page(&page).unwrap();
        assert!(told(&state, &bob).is_empty());
        state.store.restore_page(&page).unwrap();
        let limited = User { key_orgs: Some(vec!["other".into()]), ..bob.clone() };
        assert!(told(&state, &limited).is_empty());
        state.store.remove_member(&org, &bob.id).unwrap();
        assert!(told(&state, &bob).is_empty());
    }

    #[test]
    fn comments_tell_those_they_concern_once() {
        let Setup { state, people: [olga, ann, bob, eve], page, org } = setup();
        // Ann made the page; Bob is named, so he is told of that.
        let thread = start(&state, &olga, None, &page, about_page(&format!("{} look", at(&bob)))).unwrap();
        assert_eq!(told(&state, &ann)[0].0, NoticeKind::Comment);
        assert_eq!(told(&state, &bob)[0].0, NoticeKind::Mention);
        assert!(told(&state, &olga).is_empty());

        // Answering, Bob has seen it; Olga is told, and two answers are one notice.
        reply(&state, &bob, None, &thread.id, "Yes").unwrap();
        assert_eq!(list(&state, &bob).unwrap().unread, 0);
        reply(&state, &bob, None, &thread.id, "Or no").unwrap();
        assert_eq!(told(&state, &olga), [(NoticeKind::Reply, false, "Or no".to_owned())]);
        // Named in an answer: the mention, not the reply as well.
        reply(&state, &ann, None, &thread.id, &format!("{} {}?", at(&olga), at(&olga))).unwrap();
        let kinds: Vec<_> = told(&state, &olga).into_iter().map(|(kind, ..)| kind).collect();
        assert_eq!(kinds, [NoticeKind::Mention, NoticeKind::Reply]);
        assert_eq!(told(&state, &bob)[0].0, NoticeKind::Reply);
        resolve(&state, &olga, &thread.id, true).unwrap();
        assert_eq!(list(&state, &olga).unwrap().unread, 0);

        // Who can be named: members and administrators.
        let names: Vec<String> = state.store.people(&org).unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["ann", "bob", "olga", "root"]);
        assert!(!names.contains(&eve.display_name));
        state.store.read_notices(&bob.id, &ReadNotices { all: true, ..Default::default() }).unwrap();
        assert_eq!(list(&state, &bob).unwrap().unread, 0);
    }
}
