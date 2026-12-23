//! The tasks of every page of an organization, as one list. They live in the
//! notes; the table here follows the notes and is only for finding them.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use clown_core::tasks::{self, PageTask, Task, TaskFilter, TickTask, page_tasks, parse_tasks, sort};
use clown_core::{Board, Id, PageBrief, User};
use rusqlite::{Connection, params};

use crate::AppState;
use crate::auth::Auth;
use crate::comments::person;
use crate::error::{AppError, AppResult};
use crate::ops::{require_org, require_page};
use crate::store::Store;

const SCHEMA: &str = "
CREATE TABLE tasks (
    page_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    -- The whiteboard card, or empty for the note.
    node_id TEXT NOT NULL,
    line INTEGER NOT NULL,
    text TEXT NOT NULL,
    done INTEGER NOT NULL,
    -- Their ids, separated by commas.
    people TEXT NOT NULL,
    due TEXT,
    PRIMARY KEY (page_id, node_id, line)
) WITHOUT ROWID;
";

/// Makes the table where there is none yet, with the tasks already written.
pub fn init(conn: &mut Connection) -> AppResult<()> {
    if conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'tasks'")?.exists([])? {
        return Ok(());
    }
    let tx = conn.transaction()?;
    tx.execute_batch(SCHEMA)?;
    {
        let mut texts = tx.prepare(
            "SELECT id, '', markdown FROM pages UNION ALL SELECT board_id, node_id, text FROM board_nodes",
        )?;
        let mut rows = texts.query([])?;
        while let Some(row) = rows.next()? {
            let (page, node): (Id, Id) = (row.get(0)?, row.get(1)?);
            for task in parse_tasks(row.get_ref(2)?.as_str().unwrap_or_default()) {
                insert(&tx, &page, &node, &task)?;
            }
        }
    }
    Ok(tx.commit()?)
}

fn insert(db: &Connection, page: &str, node: &str, task: &Task) -> AppResult<()> {
    db.prepare_cached("INSERT INTO tasks (page_id, node_id, line, text, done, people, due) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
        .execute(params![page, node, task.line, task.text, task.done, task.people.join(","), task.due])?;
    Ok(())
}

fn split(people: &str) -> Vec<Id> {
    people.split(',').filter(|id| !id.is_empty()).map(str::to_owned).collect()
}

/// Brings a page's rows up to date. Returns its tasks when they changed.
pub fn save(db: &Connection, page: &str, markdown: &str, board: &Board) -> AppResult<Option<Vec<(Option<Id>, Task)>>> {
    let mut now = page_tasks(markdown, board);
    now.sort_by(|a, b| (&a.0, a.1.line).cmp(&(&b.0, b.1.line)));
    let mut known = db.prepare_cached(
        "SELECT node_id, line, text, done, people, due FROM tasks WHERE page_id = ?1 ORDER BY node_id, line",
    )?;
    let before = known
        .query_map([page], |r| {
            let task = Task {
                line: r.get(1)?,
                text: r.get(2)?,
                done: r.get(3)?,
                people: split(r.get_ref(4)?.as_str()?),
                due: r.get(5)?,
            };
            Ok((Some(r.get::<_, Id>(0)?).filter(|node| !node.is_empty()), task))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if before == now {
        return Ok(None);
    }
    db.execute("DELETE FROM tasks WHERE page_id = ?1", [page])?;
    for (node, task) in &now {
        insert(db, page, node.as_deref().unwrap_or_default(), task)?;
    }
    Ok(Some(now))
}

/// How many tasks each person has among these, done or not.
pub fn given(tasks: &[(Option<Id>, Task)]) -> HashMap<Id, usize> {
    let mut counts = HashMap::new();
    for person in tasks.iter().flat_map(|(_, task)| &task.people) {
        *counts.entry(person.clone()).or_default() += 1;
    }
    counts
}

impl Store {
    fn tasks(&self, org_id: &str, filter: &TaskFilter) -> AppResult<Vec<PageTask>> {
        let db = self.db();
        let names = db
            .prepare("SELECT id, display_name FROM users")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<HashMap<Id, String>, _>>()?;
        let mut stmt = db.prepare(
            "SELECT p.id, p.title, t.node_id, t.line, t.text, t.done, t.people, t.due
             FROM pages p JOIN tasks t ON t.page_id = p.id
             WHERE p.org_id = ?1 AND p.deleted_at IS NULL AND (?2 OR NOT t.done)",
        )?;
        let mut rows = stmt.query(params![org_id, filter.done])?;
        let mut tasks = Vec::new();
        while let Some(row) = rows.next()? {
            let (done, people, due) = (row.get(5)?, split(&row.get::<_, String>(6)?), row.get::<_, Option<String>>(7)?);
            if !filter.allows(done, &people, due.as_deref()) {
                continue;
            }
            tasks.push(PageTask {
                page: PageBrief { id: row.get(0)?, title: row.get(1)? },
                node_id: Some(row.get::<_, Id>(2)?).filter(|node| !node.is_empty()),
                line: row.get(3)?,
                text: row.get(4)?,
                done,
                people: people.into_iter().map(|id| (names.get(&id).cloned(), id)).map(|(name, id)| person(id, name)).collect(),
                due,
            });
        }
        sort(&mut tasks);
        Ok(tasks)
    }
}

pub fn list(state: &AppState, user: &User, org_id: &str, filter: &TaskFilter) -> AppResult<Vec<PageTask>> {
    require_org(state, user, org_id)?;
    state.store.tasks(org_id, filter)
}

/// Ticks a task or unticks it, where it is written.
pub fn tick(state: &AppState, user: &User, page_id: &str, task: &TickTask) -> AppResult<()> {
    let page = require_page(state, user, page_id)?;
    let known = state.hub.edit(&page, &user.id, |doc| tasks::tick(doc, task))?;
    if known { Ok(()) } else { Err(AppError::bad("this task has been changed or removed in the meantime")) }
}

pub async fn list_handler(
    State(state): State<AppState>,
    auth: Auth,
    Path(org): Path<Id>,
    Query(filter): Query<TaskFilter>,
) -> AppResult<Json<Vec<PageTask>>> {
    Ok(Json(list(&state, &auth.user, &org, &filter)?))
}

pub async fn tick_handler(
    State(state): State<AppState>,
    auth: Auth,
    Path(page): Path<Id>,
    Json(task): Json<TickTask>,
) -> AppResult<()> {
    tick(&state, &auth.user, &page, &task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comments::tests::{Setup, setup};
    use clown_core::BoardNode;
    use clown_core::inbox::NoticeKind;
    use clown_core::proto::ServerMsg;

    fn all() -> TaskFilter {
        TaskFilter { done: true, ..Default::default() }
    }

    fn card(id: &str, text: &str) -> BoardNode {
        serde_json::from_value(serde_json::json!({
            "id": id, "kind": "text", "page_id": null, "text": text, "x": 0.0, "y": 0.0, "w": 100.0, "h": 50.0, "color": null
        }))
        .unwrap()
    }

    #[test]
    fn the_list_follows_the_pages_and_ticks_them() {
        let Setup { state, people: [_, ann, bob, eve], page, org } = setup();
        let mut events = state.hub.events.subscribe();
        let meta = state.store.page(&page).unwrap();
        let text = format!("# Plan\n- [ ] later due:2027-01-01\n- [x] past\n- [ ] [@Bob](user:{}) none\n", bob.id);
        state.hub.edit(&meta, &ann.id, |doc| doc.set_text(&text)).unwrap();
        state.hub.edit(&meta, &ann.id, |doc| doc.put_node(&card("c", "- [ ] sooner due:2026-01-01"))).unwrap();

        let listed = |filter: &TaskFilter| {
            let tasks = list(&state, &ann, &org, filter).unwrap();
            tasks.into_iter().map(|task| (task.node_id, task.line, task.done)).collect::<Vec<_>>()
        };
        let open = [(Some("c".into()), 0, false), (None, 1, false), (None, 3, false)];
        assert_eq!(listed(&TaskFilter::default()), open);
        assert_eq!(listed(&all()).len(), 4);
        assert_eq!(listed(&TaskFilter { person: Some(bob.id.clone()), ..Default::default() }), [(None, 3, false)]);
        assert_eq!(listed(&TaskFilter { due: Some("2026-06-01".into()), ..Default::default() }).len(), 1);
        assert_eq!(list(&state, &ann, &org, &TaskFilter::default()).unwrap()[2].people[0].name, bob.display_name);
        assert!(list(&state, &eve, &org, &all()).is_err());

        // Told once, however many edits there were, and not when nothing about tasks changed.
        let told = |events: &mut tokio::sync::broadcast::Receiver<crate::hub::OrgEvent>| {
            state.hub.tell_changed();
            let msgs: Vec<ServerMsg> = std::iter::from_fn(|| events.try_recv().ok()).map(|e| e.msg).collect();
            // The page itself is announced once too.
            assert_eq!(msgs.iter().filter(|m| matches!(m, ServerMsg::PageChanged { page: p } if *p == page)).count(), 1);
            msgs.iter().filter(|m| matches!(m, ServerMsg::TasksChanged { .. })).count()
        };
        assert_eq!(told(&mut events), 1);
        state.hub.edit(&meta, &ann.id, |doc| doc.set_text(&format!("{text}More."))).unwrap();
        assert_eq!(told(&mut events), 0);

        let one = |node: Option<&str>, line, text: &str| TickTask { node_id: node.map(Into::into), line, text: text.into(), done: true };
        tick(&state, &bob, &page, &one(None, 1, "later due:2027-01-01")).unwrap();
        tick(&state, &bob, &page, &one(Some("c"), 7, "sooner due:2026-01-01")).unwrap();
        assert_eq!(told(&mut events), 1);
        assert_eq!(listed(&TaskFilter::default()), [(None, 3, false)]);
        let (note, board) = state.hub.read(&meta, |doc| (doc.text(), doc.board())).unwrap();
        assert!(note.contains("- [x] later") && board.nodes[0].text.starts_with("- [x] sooner"));
        assert!(tick(&state, &bob, &page, &one(None, 1, "other")).is_err());
        assert!(tick(&state, &bob, &page, &one(Some("gone"), 0, "sooner")).is_err());
        assert!(tick(&state, &eve, &page, &one(None, 1, "later due:2027-01-01")).is_err());

        state.store.trash_page(&page).unwrap();
        assert!(listed(&all()).is_empty());
    }

    #[test]
    fn tasks_written_before_are_found() {
        let Setup { state, people: [_, ann, ..], page, org } = setup();
        let meta = state.store.page(&page).unwrap();
        state.hub.edit(&meta, &ann.id, |doc| doc.set_text("- [ ] old due:2026-01-01")).unwrap();
        state.hub.edit(&meta, &ann.id, |doc| doc.put_node(&card("c", "- [x] on a card"))).unwrap();
        let before = list(&state, &ann, &org, &all()).unwrap();
        assert_eq!(before.len(), 2);
        state.store.db().execute_batch("DROP TABLE tasks").unwrap();
        init(&mut state.store.db()).unwrap();
        init(&mut state.store.db()).unwrap();
        assert_eq!(list(&state, &ann, &org, &all()).unwrap(), before);
    }

    #[test]
    fn being_given_a_task_is_told_as_that() {
        let Setup { state, people: [_, ann, bob, _], page, .. } = setup();
        let meta = state.store.page(&page).unwrap();
        let write = |text: &str| state.hub.edit(&meta, &ann.id, |doc| doc.set_text(text)).unwrap();
        let told = || -> Vec<(NoticeKind, String)> {
            let notices = crate::inbox::list(&state, &bob).unwrap().notices;
            notices.into_iter().map(|notice| (notice.kind, notice.text)).collect()
        };
        let at = format!("[@Bob](user:{})", bob.id);
        write(&format!("- [ ] Call {at}"));
        assert_eq!(told(), [(NoticeKind::Task, format!("Call {at}"))]);
        // Ticking it, or writing on, is not news; a second task is, once the first was seen.
        write(&format!("- [x] Call {at} today"));
        write(&format!("- [ ] Call {at} today"));
        let id = crate::inbox::list(&state, &bob).unwrap().notices[0].id.clone();
        assert!(state.store.read_notices(&bob.id, &clown_core::inbox::ReadNotices { ids: vec![id], all: false }).unwrap());
        write(&format!("- [ ] Call {at} today\n- [ ] Write {at}"));
        assert_eq!(told().len(), 2);
        assert_eq!(told()[0], (NoticeKind::Task, format!("Write {at}")));
    }
}
