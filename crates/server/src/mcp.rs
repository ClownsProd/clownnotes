//! Model Context Protocol endpoint (`POST /mcp`, streamable HTTP, stateless).
//!
//! Agents authenticate with a personal API token as a bearer token and see
//! what that user sees in the organizations the token reaches (all of them,
//! unless it was limited; see `User::key_orgs`). The tools expose the page tree, note bodies
//! and every kind of relation, including connections drawn on whiteboards.

use std::collections::HashMap;
use std::fmt::Write as _;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use clown_core::comments::{Anchor, NewThread, Thread};
use clown_core::tasks::{TaskFilter, TickTask, days_of};
use clown_core::tree::{children_map, subtree_ids};
use clown_core::*;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Auth;
use crate::comments;
use crate::tasks;
use crate::error::{AppError, AppResult};
use crate::ops;

const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "ClownNotes is a team knowledge base. Pages form a tree inside an \
organization (every page may have sub-pages). A page has a markdown note body and a whiteboard. \
Pages relate to each other in four ways: parent/child in the tree, [[Title]] links written in \
note bodies (![[Title]] on a line of its own shows that page there, ![[Title#Heading]] one section), cards placed on another page's whiteboard, and labelled connectors drawn between \
cards on a whiteboard. Start with list_orgs and get_page_tree; use get_page_relations, \
get_whiteboard or get_org_graph to follow relations. People discuss pages in comment threads \
(list_comments, add_comment). To name a person so that they are told, write [@Name](user:ID) in a \
page or a comment, with an id from list_people; list_inbox shows what the token's owner was told.";

pub async fn handler(State(state): State<AppState>, auth: Auth, Json(body): Json<Value>) -> Response {
    match body {
        Value::Array(calls) => {
            let replies: Vec<Value> = calls.iter().filter_map(|call| dispatch(&state, &auth, call)).collect();
            if replies.is_empty() { StatusCode::ACCEPTED.into_response() } else { Json(replies).into_response() }
        }
        call => match dispatch(&state, &auth, &call) {
            Some(reply) => Json(reply).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        },
    }
}

/// Handles one JSON-RPC message. Notifications produce no reply.
fn dispatch(state: &AppState, auth: &Auth, call: &Value) -> Option<Value> {
    let id = call.get("id").filter(|id| !id.is_null()).cloned();
    let method = call.get("method").and_then(Value::as_str).unwrap_or("");
    let params = call.get("params").cloned().unwrap_or(Value::Null);
    let id = id?; // no id: a notification or a response, nothing to answer

    let outcome: Result<Value, (i64, String)> = match method {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = if SUPPORTED_VERSIONS.contains(&requested) { requested } else { SUPPORTED_VERSIONS[0] };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "clownnotes", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if tools().iter().any(|tool| tool["name"] == name) {
                // A failing tool is reported inside the result so the model can react to it.
                Ok(match call_tool(state, auth, name, &args) {
                    Ok(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                    Err(e) => json!({ "content": [{ "type": "text", "text": e.message() }], "isError": true }),
                })
            } else {
                Err((-32602, format!("unknown tool: {name}")))
            }
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };
    Some(match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    })
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
    })
}

fn tools() -> Vec<Value> {
    let s = |description: &str| json!({ "type": "string", "description": description });
    vec![
        tool("list_orgs", "List the organizations you can access.", json!({}), &[]),
        tool(
            "get_page_tree",
            "Outline of an organization's page tree (parent/child hierarchy) with page ids.",
            json!({
                "org_id": s("Organization id."),
                "root_page_id": s("Only show this page and its sub-pages."),
                "max_depth": { "type": "integer", "description": "Levels to show below the root; omit for all." },
            }),
            &["org_id"],
        ),
        tool(
            "get_page",
            "A page's markdown body, its place in the tree and all of its relations.",
            json!({ "page_id": s("Page id.") }),
            &["page_id"],
        ),
        tool(
            "search_pages",
            "Find pages that hold all the given words, in any order, in their title, body or whiteboard \
             cards (case-insensitive). Put a part in double quotes to match it exactly. Title matches \
             come first, then the most recently changed.",
            json!({
                "org_id": s("Organization id."),
                "query": s("Words to look for."),
                "limit": { "type": "integer", "description": "Maximum results, default 20." },
            }),
            &["org_id", "query"],
        ),
        tool(
            "get_page_relations",
            "Everything connected to a page: ancestors, sub-pages, links it contains, links pointing \
             to it, and whiteboard connections (with their labels and the board they are drawn on).",
            json!({ "page_id": s("Page id.") }),
            &["page_id"],
        ),
        tool(
            "get_whiteboard",
            "The whiteboard of a page: its cards (page cards and text notes) and the labelled \
             connectors between them, plus a readable list of the relations they express.",
            json!({ "page_id": s("Id of the page whose whiteboard to read.") }),
            &["page_id"],
        ),
        tool(
            "get_org_graph",
            "The whole organization as a graph: every page and every page-to-page connection \
             (parent, wikilink, board_card, board_edge).",
            json!({ "org_id": s("Organization id.") }),
            &["org_id"],
        ),
        tool(
            "create_page",
            "Create a page, optionally under a parent page and with an initial markdown body.",
            json!({
                "org_id": s("Organization id."),
                "title": s("Page title."),
                "parent_id": s("Parent page id; omit for a top-level page."),
                "markdown": s("Initial body. Link to other pages with [[Their Title]]."),
            }),
            &["org_id", "title"],
        ),
        tool(
            "update_page",
            "Rename a page and/or change its body. `markdown` replaces the body; `append_markdown` adds to its end.",
            json!({
                "page_id": s("Page id."),
                "title": s("New title."),
                "markdown": s("New full body."),
                "append_markdown": s("Text to add at the end of the body."),
            }),
            &["page_id"],
        ),
        tool(
            "move_page",
            "Move a page (with its sub-pages) under another parent or to the top level.",
            json!({
                "page_id": s("Page to move."),
                "parent_id": s("New parent page id; omit to move to the top level."),
                "after_id": s("Sibling to place it after; omit to place it last."),
            }),
            &["page_id"],
        ),
        tool(
            "delete_page",
            "Move a page and its sub-pages to the trash (a person can restore them).",
            json!({ "page_id": s("Page id.") }),
            &["page_id"],
        ),
        tool(
            "whiteboard_add_card",
            "Put a card on a page's whiteboard: a page card (give card_page_id) or a text note (give text). Returns the node id.",
            json!({
                "page_id": s("Id of the page whose whiteboard to change."),
                "card_page_id": s("Page the card stands for."),
                "text": s("Text of a free-standing note."),
                "x": { "type": "number" },
                "y": { "type": "number" },
                "scale": {
                    "type": "number",
                    "description": "How large the card is drawn, text and all: 1 is the usual size, 2 twice as large (0.25 to 4).",
                },
            }),
            &["page_id"],
        ),
        tool(
            "whiteboard_connect",
            "Draw a labelled connector between two cards on a page's whiteboard. `from` and `to` are node ids, \
             or page ids — a page without a card on this board gets one automatically.",
            json!({
                "page_id": s("Id of the page whose whiteboard to change."),
                "from": s("Node id or page id the connector starts at."),
                "to": s("Node id or page id the connector ends at."),
                "label": s("What the connection means, e.g. \"depends on\"."),
                "from_side": s("Side of the `from` card it leaves: top, right, bottom or left. Leave out to face the other card."),
                "to_side": s("Side of the `to` card it arrives at: top, right, bottom or left. Leave out to face the other card."),
            }),
            &["page_id", "from", "to"],
        ),
        tool(
            "whiteboard_remove",
            "Remove a card (with its connectors) or a single connector from a page's whiteboard.",
            json!({
                "page_id": s("Id of the page whose whiteboard to change."),
                "node_id": s("Card to remove."),
                "edge_id": s("Connector to remove."),
            }),
            &["page_id"],
        ),
        tool(
            "list_tasks",
            "The tasks of an organization: every list item with a checkbox (- [ ] ...) on any page or whiteboard card, \
             by due date. A task names who it is for as [@Name](user:ID) and when it is due as due:YYYY-MM-DD; to add \
             or change one, edit the page it is on.",
            json!({
                "org_id": s("Organization id."),
                "person": s("Only tasks of this person (an id from list_people)."),
                "due": s("Only tasks due on this date or before it, as YYYY-MM-DD."),
                "include_done": { "type": "boolean", "description": "Also list those that are done; default false." },
            }),
            &["org_id"],
        ),
        tool(
            "set_task_done",
            "Tick a task from list_tasks, or untick it, on the page it is written on.",
            json!({
                "page_id": s("The page the task is on."),
                "node_id": s("The whiteboard card it is on, if it is on one."),
                "line": { "type": "integer", "description": "Its line, as listed." },
                "text": s("Its text, exactly as listed."),
                "done": { "type": "boolean", "description": "false unticks it; default true." },
            }),
            &["page_id", "line", "text"],
        ),
        tool(
            "list_people",
            "The people who can open an organization's pages, with the ids to mention them by: [@Name](user:ID).",
            json!({ "org_id": s("Organization id.") }),
            &["org_id"],
        ),
        tool(
            "list_comments",
            "The comment threads of a page: what each is about (the page, a piece of its text or a whiteboard card) \
             and the comments in it, oldest first.",
            json!({
                "page_id": s("Page id."),
                "include_resolved": { "type": "boolean", "description": "Also list resolved threads; default false." },
            }),
            &["page_id"],
        ),
        tool(
            "add_comment",
            "Comment on a page, or reply in a thread. Give thread_id to reply (this opens a resolved thread again); \
             otherwise page_id, with quote or node_id when it is about a piece of text or a whiteboard card.",
            json!({
                "body": s("The comment, in markdown."),
                "thread_id": s("Thread to reply in."),
                "page_id": s("Page to start a thread on."),
                "quote": s("The piece of the page's markdown it is about, exactly as get_page returns it."),
                "node_id": s("The whiteboard card it is about."),
            }),
            &["body"],
        ),
        tool(
            "resolve_thread",
            "Mark a comment thread as resolved, or open it again.",
            json!({
                "thread_id": s("Thread id."),
                "resolved": { "type": "boolean", "description": "false opens the thread again; default true." },
            }),
            &["thread_id"],
        ),
        tool(
            "list_inbox",
            "What the token's owner was told: mentions of them, answers in their threads and comments on their pages, \
             newest first. Reading it here does not mark it as read.",
            json!({ "include_read": { "type": "boolean", "description": "Also list what was read; default false." } }),
            &[],
        ),
    ]
}

fn flag(args: &Value, name: &str, default: bool) -> bool {
    args.get(name).and_then(Value::as_bool).unwrap_or(default)
}

fn arg<'a>(args: &'a Value, name: &str) -> AppResult<&'a str> {
    opt(args, name).ok_or_else(|| AppError::bad(format!("missing argument: {name}")))
}

fn opt<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty())
}

fn pretty(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn call_tool(state: &AppState, auth: &Auth, name: &str, args: &Value) -> AppResult<String> {
    let user = &auth.user;
    match name {
        "list_orgs" => Ok(pretty(&state.store.orgs_for(user)?)),
        "get_page_tree" => {
            let org_id = arg(args, "org_id")?;
            ops::require_org(state, user, org_id)?;
            let pages = state.store.pages(org_id)?;
            let max_depth = args.get("max_depth").and_then(Value::as_u64).map(|d| d as usize);
            Ok(outline(&pages, opt(args, "root_page_id"), max_depth))
        }
        "get_page" => {
            let detail = ops::page_detail(state, user, arg(args, "page_id")?)?;
            Ok(pretty(&json!({
                "id": detail.meta.id,
                "title": detail.meta.title,
                "org_id": detail.meta.org_id,
                "path": detail.relations.ancestors.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(),
                "markdown": detail.markdown,
                "relations": relations_json(&detail.relations),
            })))
        }
        "search_pages" => {
            let org_id = arg(args, "org_id")?;
            ops::require_org(state, user, org_id)?;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20).min(100) as usize;
            Ok(pretty(&state.store.search(org_id, arg(args, "query")?, limit)?))
        }
        "get_page_relations" => {
            let page = ops::require_page(state, user, arg(args, "page_id")?)?;
            let relations = state.store.relations(&page)?;
            Ok(pretty(&json!({
                "page": { "id": page.id, "title": page.title },
                "relations": relations_json(&relations),
            })))
        }
        "get_whiteboard" => {
            let page = ops::require_page(state, user, arg(args, "page_id")?)?;
            let board = ops::board(state, user, &page.id)?;
            Ok(pretty(&whiteboard_json(state, &page, &board)?))
        }
        "get_org_graph" => {
            let org_id = arg(args, "org_id")?;
            ops::require_org(state, user, org_id)?;
            Ok(pretty(&state.store.graph(org_id)?))
        }
        "create_page" => {
            let page = ops::create_page(
                state,
                user,
                arg(args, "org_id")?,
                CreatePageRequest {
                    parent_id: opt(args, "parent_id").map(str::to_owned),
                    title: Some(arg(args, "title")?.to_owned()),
                    markdown: args.get("markdown").and_then(Value::as_str).map(str::to_owned),
                },
            )?;
            Ok(pretty(&page))
        }
        "update_page" => {
            let page_id = arg(args, "page_id")?;
            let page = ops::require_page(state, user, page_id)?;
            if let Some(title) = opt(args, "title") {
                ops::update_page(state, user, page_id, UpdatePageRequest { title: Some(title.to_owned()), icon: None, whiteboard: None })?;
            }
            let replace = args.get("markdown").and_then(Value::as_str);
            let append = args.get("append_markdown").and_then(Value::as_str);
            if replace.is_some() || append.is_some() {
                state.hub.edit(&page, &user.id, |doc| {
                    let mut text = replace.map(str::to_owned).unwrap_or_else(|| doc.text());
                    if let Some(extra) = append {
                        if !text.is_empty() && !text.ends_with('\n') {
                            text.push('\n');
                        }
                        text.push_str(extra);
                    }
                    doc.set_text(&text).map(|_| ())
                })?;
            }
            Ok(pretty(&state.store.page(page_id)?))
        }
        "move_page" => {
            let after_id = opt(args, "after_id").map(str::to_owned);
            let page = ops::move_page(
                state,
                user,
                arg(args, "page_id")?,
                MovePageRequest {
                    parent_id: opt(args, "parent_id").map(str::to_owned),
                    append: after_id.is_none(),
                    after_id,
                },
            )?;
            Ok(pretty(&page))
        }
        "delete_page" => {
            ops::delete_page(state, user, arg(args, "page_id")?)?;
            Ok("Moved to the trash.".to_owned())
        }
        "list_tasks" => {
            let filter = TaskFilter {
                done: flag(args, "include_done", false),
                person: opt(args, "person").map(str::to_owned),
                due: opt(args, "due").map(str::to_owned),
            };
            if filter.due.as_deref().is_some_and(|due| days_of(due).is_none()) {
                return Err(AppError::bad("due must be a date written YYYY-MM-DD"));
            }
            Ok(pretty(&tasks::list(state, user, arg(args, "org_id")?, &filter)?))
        }
        "set_task_done" => {
            let line = args.get("line").and_then(Value::as_u64).ok_or_else(|| AppError::bad("line must be a number"))?;
            let done = flag(args, "done", true);
            let task = TickTask {
                node_id: opt(args, "node_id").map(str::to_owned),
                line: line.try_into().unwrap_or(u32::MAX),
                text: arg(args, "text")?.to_owned(),
                done,
            };
            tasks::tick(state, user, arg(args, "page_id")?, &task)?;
            Ok(if done { "Done." } else { "Open again." }.to_owned())
        }
        "list_people" => {
            let org_id = arg(args, "org_id")?;
            ops::require_org(state, user, org_id)?;
            Ok(pretty(&state.store.people(org_id)?))
        }
        "list_comments" => {
            let page = ops::require_page(state, user, arg(args, "page_id")?)?;
            let mut threads = comments::list(state, user, &page.id)?.threads;
            if !flag(args, "include_resolved", false) {
                threads.retain(|thread| thread.resolved_at.is_none());
            }
            state.hub.read(&page, |doc| pretty(&threads.iter().map(|thread| thread_json(doc, thread)).collect::<Vec<_>>()))
        }
        "add_comment" => {
            let (via, body) = (comments::via(state, auth)?, arg(args, "body")?);
            let thread = match opt(args, "thread_id") {
                Some(id) => comments::reply(state, user, via.as_deref(), id, body)?,
                None => {
                    let page = ops::require_page(state, user, arg(args, "page_id")?)?;
                    let anchor = state.hub.read(&page, |doc| thread_anchor(doc, args))??;
                    let new = NewThread { anchor, body: body.to_owned() };
                    comments::start(state, user, via.as_deref(), &page.id, new)?
                }
            };
            let page = state.store.page(&thread.page_id)?;
            state.hub.read(&page, |doc| pretty(&thread_json(doc, &thread)))
        }
        "resolve_thread" => {
            let resolved = flag(args, "resolved", true);
            comments::resolve(state, user, arg(args, "thread_id")?, resolved)?;
            Ok(if resolved { "Resolved." } else { "Open again." }.to_owned())
        }
        "list_inbox" => {
            let mut inbox = crate::inbox::list(state, user)?;
            if !flag(args, "include_read", false) {
                inbox.notices.retain(|notice| !notice.read);
            }
            Ok(pretty(&inbox))
        }
        "whiteboard_add_card" => {
            let board_page = ops::require_page(state, user, arg(args, "page_id")?)?;
            let card_page = match opt(args, "card_page_id") {
                Some(id) => Some(same_org(state, user, &board_page, id)?),
                None => None,
            };
            let text = opt(args, "text").unwrap_or("").to_owned();
            if card_page.is_none() && text.is_empty() {
                return Err(AppError::bad("give either card_page_id or text"));
            }
            let position = args.get("x").and_then(Value::as_f64).zip(args.get("y").and_then(Value::as_f64));
            let scale = args.get("scale").and_then(Value::as_f64).map(clown_core::doc::clamp_scale).unwrap_or(1.0);
            let id = state.hub.edit(&board_page, &user.id, |doc| {
                let mut node = new_node(doc, card_page.as_ref().map(|p| p.id.clone()), text, position);
                // The width on the board grows with the card, so its text wraps as at 1.
                (node.scale, node.w) = (scale, node.w * scale);
                doc.put_node(&node)?;
                Ok(node.id)
            })?;
            Ok(pretty(&json!({ "node_id": id })))
        }
        "whiteboard_connect" => {
            let board_page = ops::require_page(state, user, arg(args, "page_id")?)?;
            let (from, to) = (arg(args, "from")?, arg(args, "to")?);
            let label = opt(args, "label").unwrap_or("").to_owned();
            let side = |key: &str| -> Result<String, AppError> {
                match opt(args, key).unwrap_or("") {
                    side @ ("" | "top" | "right" | "bottom" | "left") => Ok(side.to_owned()),
                    _ => Err(AppError::bad(format!("`{key}` must be top, right, bottom or left"))),
                }
            };
            let (from_side, to_side) = (side("from_side")?, side("to_side")?);
            // Resolve page ids up front; anything else must be a node id.
            let as_page = |reference: &str| same_org(state, user, &board_page, reference).ok().map(|p| p.id);
            let (from_page, to_page) = (as_page(from), as_page(to));
            let outcome = state.hub.edit(&board_page, &user.id, |doc| {
                let endpoint = |reference: &str, page: &Option<Id>| -> Result<Option<Id>, doc::DocError> {
                    let board = doc.board();
                    if let Some(node) = board.nodes.iter().find(|n| n.id == reference) {
                        return Ok(Some(node.id.clone()));
                    }
                    let Some(page_id) = page else { return Ok(None) };
                    if let Some(card) = board.nodes.iter().find(|n| n.page_id.as_ref() == Some(page_id)) {
                        return Ok(Some(card.id.clone()));
                    }
                    let node = new_node(doc, Some(page_id.clone()), String::new(), None);
                    doc.put_node(&node)?;
                    Ok(Some(node.id))
                };
                let (Some(from_node), Some(to_node)) = (endpoint(from, &from_page)?, endpoint(to, &to_page)?) else {
                    return Ok(None);
                };
                let edge = BoardEdge { id: doc.new_id(), from: from_node, to: to_node, label, from_side, to_side, ..Default::default() };
                doc.put_edge(&edge)?;
                Ok(Some(edge))
            })?;
            let edge = outcome.ok_or_else(|| {
                AppError::bad("`from` and `to` must each be a node id on this whiteboard or a page id in this organization")
            })?;
            Ok(pretty(&json!({ "edge_id": edge.id, "from_node": edge.from, "to_node": edge.to })))
        }
        "whiteboard_remove" => {
            let board_page = ops::require_page(state, user, arg(args, "page_id")?)?;
            let (node, edge) = (opt(args, "node_id"), opt(args, "edge_id"));
            if node.is_none() && edge.is_none() {
                return Err(AppError::bad("give node_id or edge_id"));
            }
            state.hub.edit(&board_page, &user.id, |doc| {
                if let Some(node) = node {
                    doc.remove_node(node)?;
                }
                if let Some(edge) = edge {
                    doc.remove_edge(edge)?;
                }
                Ok(())
            })?;
            Ok("Removed.".to_owned())
        }
        _ => Err(AppError::NotFound("tool")),
    }
}

/// A page that the user can open and that is in the same organization as `board_page`.
fn same_org(state: &AppState, user: &User, board_page: &PageMeta, page_id: &str) -> AppResult<PageMeta> {
    let page = ops::require_page(state, user, page_id)?;
    if page.org_id != board_page.org_id {
        return Err(AppError::bad("that page belongs to another organization"));
    }
    Ok(page)
}

/// A new card placed on a simple grid after the existing ones, unless a position is given.
fn new_node(doc: &PageDoc, page_id: Option<Id>, text: String, position: Option<(f64, f64)>) -> BoardNode {
    let count = doc.board().nodes.len();
    let (x, y) = position.unwrap_or((40.0 + (count % 4) as f64 * 280.0, 40.0 + (count / 4) as f64 * 160.0));
    BoardNode {
        id: doc.new_id(),
        kind: if page_id.is_some() { NodeKind::Page } else { NodeKind::Text },
        page_id,
        text,
        x,
        y,
        w: 220.0,
        h: 90.0,
        color: None,
        scale: 1.0,
    }
}

fn outline(pages: &[PageMeta], root: Option<&str>, max_depth: Option<usize>) -> String {
    let map = children_map(pages);
    let mut out = String::new();
    let mut stack: Vec<(&PageMeta, usize)> = match root {
        Some(root) => pages.iter().filter(|p| p.id == root).map(|p| (p, 0)).collect(),
        None => map.get(&None).map(|roots| roots.iter().rev().map(|p| (*p, 0)).collect()).unwrap_or_default(),
    };
    if stack.is_empty() {
        return if root.is_some() { "No such page.".into() } else { "This organization has no pages yet.".into() };
    }
    while let Some((page, depth)) = stack.pop() {
        let children = map.get(&Some(page.id.as_str())).map(Vec::as_slice).unwrap_or_default();
        let _ = write!(out, "{}- {} (id: {})", "  ".repeat(depth), page.title, page.id);
        if max_depth.is_some_and(|max| depth >= max) && !children.is_empty() {
            let hidden = subtree_ids(pages, &page.id).len() - 1;
            let _ = write!(out, " [{hidden} sub-pages not shown]");
        } else {
            stack.extend(children.iter().rev().map(|p| (*p, depth + 1)));
        }
        out.push('\n');
    }
    out
}

/// What a new thread is about, as the arguments of `add_comment` say.
fn thread_anchor(doc: &PageDoc, args: &Value) -> AppResult<Anchor> {
    if let Some(quote) = opt(args, "quote") {
        let text = doc.text();
        let at = text.find(quote).ok_or_else(|| AppError::bad("the page does not contain this quote; copy it exactly from get_page"))?;
        let (start, end) = doc
            .anchor_text(at..at + quote.len())
            .ok_or_else(|| AppError::bad("this is not a piece of the page's text"))?;
        return Ok(Anchor::Text { start, end, quote: quote.to_owned() });
    }
    match opt(args, "node_id") {
        Some(id) if doc.board().nodes.iter().any(|node| node.id == id) => Ok(Anchor::Card { node: id.to_owned() }),
        Some(_) => Err(AppError::bad("the page's whiteboard has no such card")),
        None => Ok(Anchor::Page),
    }
}

fn thread_json(doc: &PageDoc, thread: &Thread) -> Value {
    let about = match &thread.anchor {
        Anchor::Page => json!({ "kind": "page" }),
        Anchor::Text { start, end, quote } => match doc.places().find_text(start, end, quote) {
            Some(range) => json!({ "kind": "text", "text": &doc.text()[range] }),
            None => json!({ "kind": "text", "text": quote, "removed_since": true }),
        },
        Anchor::Card { node } => json!({ "kind": "card", "node_id": node }),
    };
    json!({
        "thread_id": thread.id,
        "about": about,
        "resolved_by": thread.resolved_by,
        "comments": thread.comments,
    })
}

fn relation_json(relation: &Relation) -> Value {
    let mut value = json!({
        "kind": relation.kind,
        "page": relation.page,
    });
    if let Some(title) = &relation.target_title {
        // A wikilink to a page that does not exist, or a text note on a board.
        value["text"] = json!(title);
    }
    if let Some(label) = &relation.label {
        value["label"] = json!(label);
    }
    if let Some(board) = &relation.board {
        value["on_whiteboard_of"] = json!(board);
    }
    value
}

fn relations_json(relations: &PageRelations) -> Value {
    json!({
        "parent": relations.ancestors.last(),
        "ancestors": relations.ancestors,
        "children": relations.children,
        "outgoing": relations.outgoing.iter().map(relation_json).collect::<Vec<_>>(),
        "incoming": relations.incoming.iter().map(relation_json).collect::<Vec<_>>(),
    })
}

fn whiteboard_json(state: &AppState, page: &PageMeta, board: &Board) -> AppResult<Value> {
    let titles: HashMap<Id, String> =
        state.store.pages(&page.org_id)?.into_iter().map(|p| (p.id, p.title)).collect();
    let describe = |node: &BoardNode| -> String {
        match &node.page_id {
            Some(id) => titles.get(id).cloned().unwrap_or_else(|| "(deleted page)".into()),
            None => format!("\"{}\"", node.text),
        }
    };
    let by_id: HashMap<&str, &BoardNode> = board.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let nodes: Vec<Value> = board
        .nodes
        .iter()
        .map(|node| {
            json!({
                "node_id": node.id,
                "kind": node.kind,
                "page": node.page_id.as_ref().map(|id| json!({ "id": id, "title": titles.get(id) })),
                // The page's own note body, placed on its whiteboard.
                "is_this_page": node.page_id.as_deref() == Some(page.id.as_str()),
                "text": Some(&node.text).filter(|t| !t.is_empty()),
                "x": node.x,
                "y": node.y,
                // How large it is drawn; 1 is the usual size.
                "scale": node.scale,
            })
        })
        .collect();
    let mut edges = Vec::new();
    let mut readable = Vec::new();
    for edge in &board.edges {
        let (Some(from), Some(to)) = (by_id.get(edge.from.as_str()), by_id.get(edge.to.as_str())) else { continue };
        edges.push(json!({
            "edge_id": edge.id,
            "from_node": edge.from,
            "to_node": edge.to,
            "from_page_id": from.page_id,
            "to_page_id": to.page_id,
            "label": Some(&edge.label).filter(|l| !l.is_empty()),
        }));
        readable.push(if edge.label.is_empty() {
            format!("{} -> {}", describe(from), describe(to))
        } else {
            format!("{} -[{}]-> {}", describe(from), edge.label, describe(to))
        });
    }
    Ok(json!({
        "whiteboard_of": { "id": page.id, "title": page.title },
        "nodes": nodes,
        "edges": edges,
        "relations": readable,
        // Freehand lines carry no meaning a reader could rely on; only their number is given.
        "freehand_drawings": board.strokes.len(),
    }))
}

/// `GET /mcp` would open a server-to-client stream, which this server does not offer.
pub async fn no_stream() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}
