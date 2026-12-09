//! Page operations shared by the REST API and the MCP tools. Each one checks
//! access, changes storage and documents, and announces the change.

use clown_core::links::{normalize_title, rename_wikilinks};
use clown_core::proto::ServerMsg;
use clown_core::*;

use crate::AppState;
use crate::error::{AppError, AppResult};

pub fn require_org(state: &AppState, user: &User, org_id: &str) -> AppResult<()> {
    if state.store.can_access_org(user, org_id)? { Ok(()) } else { Err(AppError::Forbidden) }
}

/// The page, if it exists and the user may open its organization.
pub fn require_page(state: &AppState, user: &User, page_id: &str) -> AppResult<PageMeta> {
    let page = state.store.page(page_id)?;
    require_org(state, user, &page.org_id)?;
    Ok(page)
}

fn tree_changed(state: &AppState, org_id: &str) {
    state.hub.notify(org_id, ServerMsg::TreeChanged { org: org_id.to_owned() });
}

pub fn create_page(state: &AppState, user: &User, org_id: &str, req: CreatePageRequest) -> AppResult<PageMeta> {
    require_org(state, user, org_id)?;
    let page = state.store.create_page(
        org_id,
        req.parent_id.as_deref(),
        req.title.as_deref().unwrap_or(""),
        &user.id,
    )?;
    if let Some(markdown) = req.markdown.filter(|m| !m.is_empty()) {
        state.hub.edit(&page, &user.id, |doc| doc.set_text(&markdown).map(|_| ()))?;
    }
    tree_changed(state, org_id);
    Ok(page)
}

pub fn update_page(state: &AppState, user: &User, page_id: &str, req: UpdatePageRequest) -> AppResult<PageMeta> {
    let page = require_page(state, user, page_id)?;
    if let Some(whiteboard) = req.whiteboard {
        state.store.set_whiteboard(page_id, whiteboard)?;
    }
    if let Some(icon) = &req.icon {
        state.store.set_icon(page_id, Some(icon.trim()).filter(|i| !i.is_empty()))?;
    }
    if let Some(title) = &req.title {
        state.store.set_title(page_id, title)?;
        let renamed = state.store.page(page_id)?;
        if normalize_title(&renamed.title) != normalize_title(&page.title) {
            // Keep `[[Old title]]` links in other notes pointing at this page.
            for source_id in state.store.pages_linking_to_title(&page.org_id, &page.title)? {
                let Ok(source) = state.store.page(&source_id) else { continue };
                state.hub.edit(&source, &user.id, |doc| {
                    if let Some(text) = rename_wikilinks(&doc.text(), &page.title, &renamed.title) {
                        doc.set_text(&text)?;
                    }
                    Ok(())
                })?;
            }
        }
    }
    tree_changed(state, &page.org_id);
    state.store.page(page_id)
}

pub fn move_page(state: &AppState, user: &User, page_id: &str, req: MovePageRequest) -> AppResult<PageMeta> {
    let page = require_page(state, user, page_id)?;
    state.store.move_page(page_id, req.parent_id.as_deref(), req.after_id.as_deref(), req.append)?;
    tree_changed(state, &page.org_id);
    state.store.page(page_id)
}

pub fn delete_page(state: &AppState, user: &User, page_id: &str) -> AppResult<()> {
    let page = require_page(state, user, page_id)?;
    state.store.trash_page(page_id)?;
    tree_changed(state, &page.org_id);
    Ok(())
}

pub fn restore_page(state: &AppState, user: &User, page_id: &str) -> AppResult<PageMeta> {
    let org_id = state.store.org_of_any_page(page_id)?;
    require_org(state, user, &org_id)?;
    state.store.restore_page(page_id)?;
    tree_changed(state, &org_id);
    state.store.page(page_id)
}

pub fn page_detail(state: &AppState, user: &User, page_id: &str) -> AppResult<PageDetail> {
    let meta = require_page(state, user, page_id)?;
    Ok(PageDetail {
        markdown: state.store.markdown(page_id)?,
        relations: state.store.relations(&meta)?,
        meta,
    })
}

pub fn relations(state: &AppState, user: &User, page_id: &str) -> AppResult<PageRelations> {
    let page = require_page(state, user, page_id)?;
    state.store.relations(&page)
}

pub fn board(state: &AppState, user: &User, page_id: &str) -> AppResult<Board> {
    let page = require_page(state, user, page_id)?;
    state.hub.read(&page, |doc| doc.board())
}

// ---- Public links ----

/// How a page is shared: its own link, or the link of a page above it.
pub fn share_info(state: &AppState, user: &User, page_id: &str) -> AppResult<ShareInfo> {
    let page = require_page(state, user, page_id)?;
    let pages = state.store.pages(&page.org_id)?;
    let mut inherited_from = None;
    // Nearest first: `ancestors` lists them from the top down.
    for ancestor in tree::ancestors(&pages, page_id).into_iter().rev() {
        if state.store.share_of(&ancestor.id)?.is_some() {
            inherited_from = Some(PageBrief { id: ancestor.id.clone(), title: ancestor.title.clone() });
            break;
        }
    }
    Ok(ShareInfo {
        token: state.store.share_of(page_id)?,
        inherited_from,
        page_count: tree::subtree_ids(&pages, page_id).len(),
    })
}

pub fn share_page(state: &AppState, user: &User, page_id: &str) -> AppResult<ShareInfo> {
    let page = require_page(state, user, page_id)?;
    state.store.create_share(page_id, &user.id)?;
    // Sidebars mark shared pages, so they refetch.
    tree_changed(state, &page.org_id);
    share_info(state, user, page_id)
}

pub fn unshare_page(state: &AppState, user: &User, page_id: &str) -> AppResult<()> {
    let page = require_page(state, user, page_id)?;
    state.store.delete_share(page_id)?;
    tree_changed(state, &page.org_id);
    Ok(())
}

/// The pages a public link shows: its page and everything below it, as the
/// tree is now. Needs no account; the token is the permission.
pub fn shared_tree(state: &AppState, token: &str) -> AppResult<SharedTree> {
    let root = state.store.shared_root(token)?;
    let all = state.store.pages(&root.org_id)?;
    let ids = tree::subtree_ids(&all, &root.id);
    let mut pages: Vec<PageMeta> = all.into_iter().filter(|p| ids.contains(&p.id)).collect();
    // The shared page is the top of what the visitor sees; where it sits in
    // the organization is not theirs to know.
    for page in &mut pages {
        if page.id == root.id {
            page.parent_id = None;
        }
    }
    Ok(SharedTree { root_id: root.id, pages })
}

/// One page of a public link, with only the relations that stay inside it.
pub fn shared_page(state: &AppState, token: &str, page_id: &str) -> AppResult<SharedPage> {
    let tree = shared_tree(state, token)?;
    let inside = |id: &str| tree.pages.iter().any(|p| p.id == id);
    if !inside(page_id) {
        return Err(AppError::NotFound("shared page"));
    }
    // Read with the real parent, then present the trimmed tree's version.
    let stored = state.store.page(page_id)?;
    let mut relations = state.store.relations(&stored)?;
    relations.ancestors.retain(|page| inside(&page.id));
    let keep = |relation: &Relation| {
        relation.page.as_ref().is_some_and(|page| inside(&page.id))
            && relation.board.as_ref().is_none_or(|board| inside(&board.id))
    };
    relations.outgoing.retain(keep);
    relations.incoming.retain(keep);
    // A copy of the current state only. The stored document also holds its
    // edit history, deleted text included, which a visitor must not receive.
    let snapshot = state
        .hub
        .read(&stored, |doc| PageDoc::clean(&doc.text(), &doc.board()).map(|copy| copy.snapshot()))??;
    let snapshot = proto::b64_encode(&snapshot);
    let meta = tree.pages.into_iter().find(|p| p.id == page_id).ok_or(AppError::NotFound("shared page"))?;
    Ok(SharedPage { meta, snapshot, relations })
}

// ---- Page history ----

pub fn versions(state: &AppState, user: &User, page_id: &str) -> AppResult<Vec<PageVersion>> {
    require_page(state, user, page_id)?;
    state.store.versions(page_id)
}

pub fn version(state: &AppState, user: &User, page_id: &str, version_id: &str) -> AppResult<PageVersionDetail> {
    require_page(state, user, page_id)?;
    state.store.version(page_id, version_id)
}

/// Rolls a page back to a saved version. Its state before that is saved as
/// a version first, so the rollback can itself be undone.
pub fn restore_version(state: &AppState, user: &User, page_id: &str, version_id: &str) -> AppResult<PageMeta> {
    let page = require_page(state, user, page_id)?;
    let saved = state.store.version(page_id, version_id)?;
    state.hub.edit_as(&page, &user.id, Some("restore"), |doc| {
        doc.set_text(&saved.markdown)?;
        doc.set_board(&saved.board)
    })?;
    state.store.page(page_id)
}
