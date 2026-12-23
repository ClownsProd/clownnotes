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

/// Administrators and the organization's owners pass; members do not.
pub fn require_org_owner(state: &AppState, user: &User, org_id: &str) -> AppResult<()> {
    require_org(state, user, org_id)?;
    if state.store.is_org_owner(user, org_id)? { Ok(()) } else { Err(AppError::Forbidden) }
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

/// The organization's trash, and whether the user may empty it.
pub fn trash(state: &AppState, user: &User, org_id: &str) -> AppResult<Trash> {
    require_org(state, user, org_id)?;
    Ok(Trash {
        pages: state.store.trash(org_id)?,
        keep_days: TRASH_KEEP_DAYS,
        can_delete: state.store.is_org_owner(user, org_id)?,
    })
}

/// Deletes a trashed page for good: for owners and administrators.
pub fn purge_page(state: &AppState, user: &User, page_id: &str) -> AppResult<()> {
    let org_id = state.store.org_of_any_page(page_id)?;
    require_org_owner(state, user, &org_id)?;
    let gone = state.store.purge_page(page_id)?;
    state.hub.forget(&gone);
    Ok(())
}

/// Deletes everything in the organization's trash for good.
pub fn empty_trash(state: &AppState, user: &User, org_id: &str) -> AppResult<()> {
    require_org_owner(state, user, org_id)?;
    let gone = state.store.purge_trash(Some(org_id), None)?;
    state.hub.forget(&gone);
    Ok(())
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

/// The pages a public link shows, as the tree is now: its page and
/// everything below it, or every live page of a published organization.
/// Needs no account; the token is the permission.
pub fn shared_tree(state: &AppState, token: &str) -> AppResult<SharedTree> {
    let root = match state.store.share_scope(token)? {
        crate::store::ShareScope::Page(root) => root,
        crate::store::ShareScope::Org(org) => {
            let pages = state.store.pages(&org.id)?;
            let root_id = tree::children_map(&pages)
                .get(&None)
                .and_then(|top| top.first())
                .map(|p| p.id.clone())
                .unwrap_or_default();
            return Ok(SharedTree { root_id, pages, title: Some(org.name), whole_org: true });
        }
    };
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
    Ok(SharedTree { root_id: root.id, pages, title: None, whole_org: false })
}

// ---- Publishing an organization ----

pub fn publication(state: &AppState, user: &User, org_id: &str) -> AppResult<OrgPublication> {
    require_org(state, user, org_id)?;
    Ok(OrgPublication {
        token: state.store.org_share_of(org_id)?,
        can_change: state.store.is_org_owner(user, org_id)?,
        page_count: state.store.pages(org_id)?.len(),
    })
}

pub fn publish_org(state: &AppState, user: &User, org_id: &str) -> AppResult<OrgPublication> {
    require_org_owner(state, user, org_id)?;
    state.store.create_org_share(org_id, &user.id)?;
    tree_changed(state, org_id);
    publication(state, user, org_id)
}

pub fn unpublish_org(state: &AppState, user: &User, org_id: &str) -> AppResult<OrgPublication> {
    require_org_owner(state, user, org_id)?;
    state.store.delete_org_share(org_id)?;
    tree_changed(state, org_id);
    publication(state, user, org_id)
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
    state.hub.replace(&page, &user.id, "restore", |doc| {
        doc.set_text(&saved.markdown)?;
        doc.set_board(&saved.board)
    })?;
    state.store.page(page_id)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn a_published_organization_shows_every_live_page() {
        let store = Arc::new(crate::store::Store::in_memory().unwrap());
        let dir = std::env::temp_dir().join(format!("clown-ops-{}", crate::store::new_id()));
        let state = AppState {
            hub: Arc::new(crate::hub::Hub::new(store.clone())),
            blobs: Arc::new(crate::blobs::BlobStore::new(dir.clone(), 1 << 20).unwrap()),
            store,
            github: None,
        };
        let admin = state.store.create_user("root", "", "hash", true).unwrap();
        let owner = state.store.create_user("olga", "", "hash", false).unwrap();
        let member = state.store.create_user("max", "", "hash", false).unwrap();
        let outsider = state.store.create_user("eve", "", "hash", false).unwrap();
        let org = state.store.create_org("Docs").unwrap();
        state.store.add_member(&org.id, &owner.id, "owner").unwrap();
        state.store.add_member(&org.id, &member.id, "member").unwrap();
        let first = state.store.create_page(&org.id, None, "Intro", &owner.id).unwrap();
        let child = state.store.create_page(&org.id, Some(&first.id), "Child", &owner.id).unwrap();
        let gone = state.store.create_page(&org.id, None, "Gone", &owner.id).unwrap();
        state.store.trash_page(&gone.id).unwrap();

        // Who may publish: owners and administrators, not members or outsiders.
        assert!(matches!(publish_org(&state, &member, &org.id), Err(AppError::Forbidden)));
        assert!(matches!(publish_org(&state, &outsider, &org.id), Err(AppError::Forbidden)));
        assert!(matches!(publication(&state, &outsider, &org.id), Err(AppError::Forbidden)));
        let seen = publication(&state, &member, &org.id).unwrap();
        assert!(seen.token.is_none() && !seen.can_change);
        let published = publish_org(&state, &owner, &org.id).unwrap();
        let token = published.token.clone().unwrap();
        assert!(published.can_change && token.starts_with("cno_"));
        assert_eq!(publish_org(&state, &admin, &org.id).unwrap().token, Some(token.clone()));
        assert_eq!(publication(&state, &member, &org.id).unwrap().token, Some(token.clone()));

        // Every live page, the parent kept, the trash left out, new pages in.
        let tree = shared_tree(&state, &token).unwrap();
        assert!(tree.whole_org);
        assert_eq!(tree.title.as_deref(), Some("Docs"));
        assert_eq!(tree.root_id, first.id);
        let shown = |tree: &SharedTree| tree.pages.iter().map(|p| p.title.clone()).collect::<Vec<_>>();
        assert_eq!(shown(&tree), ["Intro", "Child"]);
        assert_eq!(tree.pages[1].parent_id.as_deref(), Some(first.id.as_str()));
        let later = state.store.create_page(&org.id, None, "Later", &member.id).unwrap();
        assert!(shown(&shared_tree(&state, &token).unwrap()).contains(&"Later".to_owned()));
        let page = shared_page(&state, &token, &child.id).unwrap();
        assert_eq!(page.relations.ancestors.first().map(|p| p.id.as_str()), Some(first.id.as_str()));
        assert!(shared_page(&state, &token, &gone.id).is_err());
        assert!(shared_page(&state, &token, &later.id).is_ok());

        // Off: the link is dead; on again: a new one.
        unpublish_org(&state, &owner, &org.id).unwrap();
        assert!(shared_tree(&state, &token).is_err());
        let again = publish_org(&state, &admin, &org.id).unwrap().token.unwrap();
        assert_ne!(again, token);
        // Page links keep working as before.
        let page_token = state.store.create_share(&child.id, &member.id).unwrap();
        let tree = shared_tree(&state, &page_token).unwrap();
        assert!(!tree.whole_org && tree.title.is_none());
        assert_eq!(shown(&tree), ["Child"]);
        // A page embedded from outside the link gives away no more than what
        // the page itself says: its text is not sent, nor can it be asked for.
        state.hub.edit(&first, &owner.id, |doc| doc.set_text("Secret plans")).unwrap();
        state.hub.edit(&child, &owner.id, |doc| doc.set_text("![[Intro]]")).unwrap();
        let page = shared_page(&state, &page_token, &child.id).unwrap();
        let sent = PageDoc::from_bytes(&proto::b64_decode(&page.snapshot).unwrap()).unwrap();
        assert_eq!(sent.text(), "![[Intro]]");
        assert!(page.relations.outgoing.is_empty());
        assert!(shared_page(&state, &page_token, &first.id).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
