//! The REST API under `/api`.

use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use clown_core::*;
use serde::Deserialize;

use crate::AppState;
use crate::auth::{Admin, Auth, SignedIn, hash_password, verify_password};
use crate::error::{AppError, AppResult};
use crate::{blobs, ops};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route("/me", get(me))
        .route("/me/password", post(change_password))
        .route("/me/github", delete(crate::github::unlink_handler))
        .route("/me/github/link", post(crate::github::link_handler))
        .route("/auth/github/start", get(crate::github::start_handler))
        .route("/auth/github/callback", get(crate::github::callback_handler))
        .route("/auth/github/finish", post(crate::github::finish_handler))
        .route("/auth/github/poll", post(crate::github::poll_handler))
        .route("/tokens", get(list_tokens).post(create_token))
        .route("/tokens/{id}", patch(update_token).delete(delete_token))
        .route("/admin/users", get(list_users).post(create_user))
        .route("/admin/users/{id}", patch(update_user).delete(delete_user))
        .route("/admin/orgs", post(create_org))
        .route("/admin/orgs/{org}", patch(rename_org).delete(delete_org))
        .route("/admin/orgs/{org}/members", post(add_member))
        .route("/admin/orgs/{org}/members/{user}", delete(remove_member))
        .route("/admin/storage", get(blobs::storage))
        .route("/admin/import", post(blobs::import).layer(DefaultBodyLimit::disable()))
        .route("/admin/orgs/{org}/blobs", get(blobs::list))
        .route("/admin/orgs/{org}/blobs/delete", post(blobs::delete_many))
        .route("/admin/blobs/{id}", delete(blobs::delete))
        .route("/orgs/{org}/members", get(list_members))
        .route("/orgs/{org}/people", get(crate::inbox::people_handler))
        .route("/orgs/{org}/blobs", post(blobs::upload).layer(DefaultBodyLimit::disable()))
        .route("/blobs/{id}", get(blobs::serve))
        .route("/blobs/{id}/{name}", get(blobs::serve))
        .route("/blob-tickets/{id}", post(blobs::ticket))
        .route("/public/{token}/blobs/{id}", get(blobs::serve_public))
        .route("/public/{token}/blobs/{id}/{name}", get(blobs::serve_public))
        .route("/orgs/{org}/pages", get(list_pages).post(create_page))
        .route("/orgs/{org}/search", get(search))
        .route("/orgs/{org}/graph", get(graph))
        .route("/orgs/{org}/tasks", get(crate::tasks::list_handler))
        .route("/pages/{id}/tasks", post(crate::tasks::tick_handler))
        .route("/orgs/{org}/trash", get(trash).delete(empty_trash))
        .route("/orgs/{org}/publish", get(get_publication).post(publish_org).delete(unpublish_org))
        .route("/orgs/{org}/import", post(crate::import_md::import).layer(DefaultBodyLimit::disable()))
        .route("/orgs/{org}/export", get(crate::export::export))
        .route("/orgs/{org}/export-ticket", post(crate::export::ticket))
        .route("/export/{ticket}", get(crate::export::download))
        .route("/orgs/{org}/shares", get(list_shares))
        .route("/pages/{id}", get(get_page).patch(update_page).delete(delete_page))
        .route("/pages/{id}/move", post(move_page))
        .route("/pages/{id}/restore", post(restore_page))
        .route("/pages/{id}/purge", post(purge_page))
        .route("/pages/{id}/relations", get(get_relations))
        .route("/pages/{id}/threads", get(crate::comments::list_handler).post(crate::comments::start_handler))
        .route("/threads/{id}/comments", post(crate::comments::reply_handler))
        .route("/threads/{id}/resolve", post(crate::comments::resolve_handler))
        .route("/threads/{id}/reopen", post(crate::comments::reopen_handler))
        .route("/inbox", get(crate::inbox::list_handler))
        .route("/inbox/read", post(crate::inbox::read_handler))
        .route("/comments/{id}", patch(crate::comments::edit_handler).delete(crate::comments::delete_handler))
        .route("/pages/{id}/board", get(get_board))
        .route("/pages/{id}/share", get(get_share).post(share_page).delete(unshare_page))
        .route("/pages/{id}/versions", get(list_versions))
        .route("/pages/{id}/versions/{version}", get(get_version))
        .route("/pages/{id}/versions/{version}/restore", post(restore_version))
        .route("/public/{token}", get(shared_tree))
        .route("/public/{token}/pages/{id}", get(shared_page))
        .route("/info", get(info))
        .route("/ws", get(crate::ws::handler))
}

// ---- Session ----

async fn login(State(state): State<AppState>, Json(req): Json<LoginRequest>) -> AppResult<Json<LoginResponse>> {
    let found = state.store.user_for_login(&req.username)?;
    // Hashing is slow by design; keep it off the async workers.
    let verified = tokio::task::spawn_blocking(move || match found {
        Some((user, hash)) if verify_password(&req.password, &hash) => Some(user),
        _ => None,
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?;
    let Some(user) = verified.filter(|user| !user.disabled) else {
        // The same answer and delay for an unknown user and a wrong password.
        tokio::time::sleep(Duration::from_millis(400)).await;
        return Err(AppError::bad("wrong username or password"));
    };
    let (token, _) = state.store.create_token(&user.id, "session", "")?;
    Ok(Json(LoginResponse { token, user }))
}

async fn logout(State(state): State<AppState>, auth: Auth) -> AppResult<()> {
    state.store.delete_token(&auth.user.id, &auth.token_id)
}

async fn me(State(state): State<AppState>, auth: Auth) -> AppResult<Json<MeResponse>> {
    let orgs = state.store.orgs_for(&auth.user)?;
    Ok(Json(MeResponse { user: auth.user, orgs }))
}

async fn change_password(
    State(state): State<AppState>,
    SignedIn(auth): SignedIn,
    Json(req): Json<ChangePasswordRequest>,
) -> AppResult<()> {
    let current = state.store.password_hash(&auth.user.id)?;
    let user_id = auth.user.id.clone();
    let new_hash = tokio::task::spawn_blocking(move || {
        if !verify_password(&req.current_password, &current) {
            return Err(AppError::bad("the current password is wrong"));
        }
        hash_password(&req.new_password)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))??;
    state.store.update_user(&user_id, None, Some(&new_hash), None, None)?;
    Ok(())
}

// ---- Personal API tokens (used by MCP clients) ----

// Signed in only: a token cannot make, widen or remove tokens.

async fn list_tokens(State(state): State<AppState>, SignedIn(auth): SignedIn) -> AppResult<Json<Vec<ApiToken>>> {
    Ok(Json(state.store.list_api_tokens(&auth.user.id)?))
}

async fn create_token(
    State(state): State<AppState>,
    SignedIn(auth): SignedIn,
    Json(req): Json<CreateTokenRequest>,
) -> AppResult<Json<CreateTokenResponse>> {
    if req.name.trim().is_empty() {
        return Err(AppError::bad("give the token a name so you can recognise it later"));
    }
    let orgs = token_orgs(&state, &auth.user, req.orgs)?;
    let (token, info) = state.store.create_token_for(&auth.user.id, "api", &req.name, &orgs)?;
    Ok(Json(CreateTokenResponse { token, info }))
}

async fn update_token(
    State(state): State<AppState>,
    SignedIn(auth): SignedIn,
    Path(id): Path<Id>,
    Json(req): Json<UpdateTokenRequest>,
) -> AppResult<()> {
    let orgs = token_orgs(&state, &auth.user, req.orgs)?;
    state.store.set_token_orgs(&auth.user.id, &id, &orgs)
}

/// The organizations a token is to be limited to: each one the user can
/// open, each once.
fn token_orgs(state: &AppState, user: &User, mut orgs: Vec<Id>) -> AppResult<Vec<Id>> {
    orgs.sort();
    orgs.dedup();
    for org in &orgs {
        if !state.store.can_access_org(user, org)? {
            return Err(AppError::NotFound("organization"));
        }
    }
    Ok(orgs)
}

async fn delete_token(State(state): State<AppState>, SignedIn(auth): SignedIn, Path(id): Path<Id>) -> AppResult<()> {
    state.store.delete_token(&auth.user.id, &id)
}

// ---- Administration ----

async fn list_users(State(state): State<AppState>, _: Admin) -> AppResult<Json<Vec<User>>> {
    Ok(Json(state.store.list_users()?))
}

async fn create_user(
    State(state): State<AppState>,
    _: Admin,
    Json(req): Json<CreateUserRequest>,
) -> AppResult<Json<User>> {
    let password = req.password.clone();
    let hash = tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))??;
    let user = state.store.create_user(
        &req.username,
        req.display_name.as_deref().unwrap_or(""),
        &hash,
        req.is_admin,
    )?;
    Ok(Json(user))
}

async fn update_user(
    State(state): State<AppState>,
    Admin(admin): Admin,
    Path(id): Path<Id>,
    Json(req): Json<UpdateUserRequest>,
) -> AppResult<Json<User>> {
    let target = state.store.user(&id)?;
    // Never leave the application without an administrator who can sign in.
    let loses_admin = target.is_admin
        && !target.disabled
        && (req.is_admin == Some(false) || req.disabled == Some(true));
    if loses_admin && state.store.active_admin_count()? <= 1 {
        let whose = if admin.id == id { "your own" } else { "the last" };
        return Err(AppError::bad(format!("this would remove {whose} administrator access; add another administrator first")));
    }
    let hash = match req.password {
        Some(password) => Some(
            tokio::task::spawn_blocking(move || hash_password(&password))
                .await
                .map_err(|e| AppError::Internal(e.to_string()))??,
        ),
        None => None,
    };
    let mut user =
        state.store.update_user(&id, req.display_name.as_deref(), hash.as_deref(), req.is_admin, req.disabled)?;
    if user.disabled {
        state.hub.disconnect(&id);
    }
    if req.unlink_github == Some(true) {
        user = state.store.unlink_github(&id)?;
    }
    Ok(Json(user))
}

async fn delete_user(State(state): State<AppState>, Admin(admin): Admin, Path(id): Path<Id>) -> AppResult<()> {
    if admin.id == id {
        return Err(AppError::bad("you cannot delete your own account; another administrator can"));
    }
    state.store.delete_user(&id)?;
    state.hub.disconnect(&id);
    Ok(())
}

async fn create_org(State(state): State<AppState>, _: Admin, Json(req): Json<CreateOrgRequest>) -> AppResult<Json<Org>> {
    Ok(Json(state.store.create_org(&req.name)?))
}

async fn rename_org(
    State(state): State<AppState>,
    _: Admin,
    Path(org): Path<Id>,
    Json(req): Json<CreateOrgRequest>,
) -> AppResult<Json<Org>> {
    Ok(Json(state.store.rename_org(&org, &req.name)?))
}

async fn delete_org(State(state): State<AppState>, _: Admin, Path(org): Path<Id>) -> AppResult<()> {
    state.store.delete_org(&org)?;
    // Its files went with it; their bytes are not needed any more.
    state.blobs.sweep(&state.store);
    Ok(())
}

async fn add_member(
    State(state): State<AppState>,
    _: Admin,
    Path(org): Path<Id>,
    Json(req): Json<AddMemberRequest>,
) -> AppResult<()> {
    state.store.add_member(&org, &req.user_id, req.role.as_deref().unwrap_or("member"))
}

async fn remove_member(State(state): State<AppState>, _: Admin, Path((org, user)): Path<(Id, Id)>) -> AppResult<()> {
    state.store.remove_member(&org, &user)
}

// ---- Organizations ----

async fn list_members(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<Json<Vec<OrgMember>>> {
    ops::require_org(&state, &auth.user, &org)?;
    Ok(Json(state.store.org_members(&org)?))
}

async fn list_pages(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<Json<Vec<PageMeta>>> {
    ops::require_org(&state, &auth.user, &org)?;
    Ok(Json(state.store.pages(&org)?))
}

async fn create_page(
    State(state): State<AppState>,
    auth: Auth,
    Path(org): Path<Id>,
    Json(req): Json<CreatePageRequest>,
) -> AppResult<Json<PageMeta>> {
    Ok(Json(ops::create_page(&state, &auth.user, &org, req)?))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    limit: Option<usize>,
}

async fn search(
    State(state): State<AppState>,
    auth: Auth,
    Path(org): Path<Id>,
    Query(query): Query<SearchQuery>,
) -> AppResult<Json<Vec<SearchHit>>> {
    ops::require_org(&state, &auth.user, &org)?;
    Ok(Json(state.store.search(&org, &query.q, query.limit.unwrap_or(30).min(200))?))
}

async fn graph(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<Json<OrgGraph>> {
    ops::require_org(&state, &auth.user, &org)?;
    Ok(Json(state.store.graph(&org)?))
}

async fn trash(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<Json<Trash>> {
    Ok(Json(ops::trash(&state, &auth.user, &org)?))
}

async fn empty_trash(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<()> {
    ops::empty_trash(&state, &auth.user, &org)
}

async fn purge_page(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<()> {
    ops::purge_page(&state, &auth.user, &id)
}

// ---- Pages ----

async fn get_page(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<PageDetail>> {
    Ok(Json(ops::page_detail(&state, &auth.user, &id)?))
}

async fn update_page(
    State(state): State<AppState>,
    auth: Auth,
    Path(id): Path<Id>,
    Json(req): Json<UpdatePageRequest>,
) -> AppResult<Json<PageMeta>> {
    Ok(Json(ops::update_page(&state, &auth.user, &id, req)?))
}

async fn delete_page(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<()> {
    ops::delete_page(&state, &auth.user, &id)
}

async fn move_page(
    State(state): State<AppState>,
    auth: Auth,
    Path(id): Path<Id>,
    Json(req): Json<MovePageRequest>,
) -> AppResult<Json<PageMeta>> {
    Ok(Json(ops::move_page(&state, &auth.user, &id, req)?))
}

async fn restore_page(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<PageMeta>> {
    Ok(Json(ops::restore_page(&state, &auth.user, &id)?))
}

async fn get_relations(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<PageRelations>> {
    Ok(Json(ops::relations(&state, &auth.user, &id)?))
}

async fn get_board(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<Board>> {
    Ok(Json(ops::board(&state, &auth.user, &id)?))
}

// ---- Page history ----

async fn list_versions(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<Vec<PageVersion>>> {
    Ok(Json(ops::versions(&state, &auth.user, &id)?))
}

async fn get_version(
    State(state): State<AppState>,
    auth: Auth,
    Path((id, version)): Path<(Id, Id)>,
) -> AppResult<Json<PageVersionDetail>> {
    Ok(Json(ops::version(&state, &auth.user, &id, &version)?))
}

async fn restore_version(
    State(state): State<AppState>,
    auth: Auth,
    Path((id, version)): Path<(Id, Id)>,
) -> AppResult<Json<PageMeta>> {
    Ok(Json(ops::restore_version(&state, &auth.user, &id, &version)?))
}

// ---- Public links ----

async fn get_share(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<ShareInfo>> {
    Ok(Json(ops::share_info(&state, &auth.user, &id)?))
}

async fn share_page(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<Json<ShareInfo>> {
    Ok(Json(ops::share_page(&state, &auth.user, &id)?))
}

async fn unshare_page(State(state): State<AppState>, auth: Auth, Path(id): Path<Id>) -> AppResult<()> {
    ops::unshare_page(&state, &auth.user, &id)
}

/// The organization's pages that have a public link, so members can see
/// what is visible from outside.
async fn list_shares(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<Json<Vec<Id>>> {
    ops::require_org(&state, &auth.user, &org)?;
    Ok(Json(state.store.shared_pages(&org)?))
}

// The two below take no `Auth`: whoever holds the link may read.

async fn get_publication(
    State(state): State<AppState>,
    auth: Auth,
    Path(org): Path<Id>,
) -> AppResult<Json<OrgPublication>> {
    Ok(Json(ops::publication(&state, &auth.user, &org)?))
}

async fn publish_org(State(state): State<AppState>, auth: Auth, Path(org): Path<Id>) -> AppResult<Json<OrgPublication>> {
    Ok(Json(ops::publish_org(&state, &auth.user, &org)?))
}

async fn unpublish_org(
    State(state): State<AppState>,
    auth: Auth,
    Path(org): Path<Id>,
) -> AppResult<Json<OrgPublication>> {
    Ok(Json(ops::unpublish_org(&state, &auth.user, &org)?))
}

async fn shared_tree(State(state): State<AppState>, Path(token): Path<String>) -> AppResult<Json<SharedTree>> {
    Ok(Json(ops::shared_tree(&state, &token)?))
}

async fn shared_page(
    State(state): State<AppState>,
    Path((token, id)): Path<(String, Id)>,
) -> AppResult<Json<SharedPage>> {
    Ok(Json(ops::shared_page(&state, &token, &id)?))
}

/// Lets a client check that an address is a ClownNotes server.
async fn info(State(state): State<AppState>) -> Json<ServerInfo> {
    Json(ServerInfo {
        name: SERVER_NAME.into(),
        version: env!("CARGO_PKG_VERSION").into(),
        github: state.github.is_some(),
    })
}
