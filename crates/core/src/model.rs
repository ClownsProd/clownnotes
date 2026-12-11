//! Types exchanged over the REST API.

use serde::{Deserialize, Serialize};

use crate::doc::Board;

pub type Id = String;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct User {
    pub id: Id,
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub disabled: bool,
    /// The GitHub account linked for signing in, by its login name.
    #[serde(default)]
    pub github_login: Option<String>,
    /// On the server only, never sent: the organizations the API token this
    /// request came with is limited to (`None`: every one the user can open).
    #[serde(skip)]
    pub key_orgs: Option<Vec<Id>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Org {
    pub id: Id,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OrgMember {
    pub user: User,
    /// `owner` or `member`.
    pub role: String,
}

/// A page's place in the tree. Content lives in the page document.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PageMeta {
    pub id: Id,
    pub org_id: Id,
    /// `None` for a top-level page.
    pub parent_id: Option<Id>,
    /// Sort key among siblings, ascending.
    pub position: f64,
    pub title: String,
    pub icon: Option<String>,
    /// Whether the page opens on its whiteboard rather than its note.
    #[serde(default)]
    pub whiteboard: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PageBrief {
    pub id: Id,
    pub title: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// `[[Title]]` or `[text](page:ID)` in a note body.
    Wikilink,
    /// A connector between two page cards on a whiteboard.
    BoardEdge,
    /// A page card placed on another page's whiteboard.
    BoardCard,
}

/// One relation seen from a page: the page on the other end and how they relate.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Relation {
    pub kind: LinkKind,
    /// The other page; `None` when a wikilink names a page that does not exist.
    pub page: Option<PageBrief>,
    /// The link text as written, for unresolved wikilinks.
    pub target_title: Option<String>,
    /// Connector label, for whiteboard edges.
    pub label: Option<String>,
    /// The page whose whiteboard holds this relation, for board kinds.
    pub board: Option<PageBrief>,
}

/// Everything that connects a page to other pages.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PageRelations {
    /// Root first, direct parent last.
    pub ancestors: Vec<PageBrief>,
    pub children: Vec<PageBrief>,
    pub outgoing: Vec<Relation>,
    pub incoming: Vec<Relation>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PageDetail {
    pub meta: PageMeta,
    pub markdown: String,
    pub relations: PageRelations,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub page: PageBrief,
    pub snippet: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ApiToken {
    pub id: Id,
    pub name: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    /// The organizations the token may reach; empty: every one its owner can.
    #[serde(default)]
    pub orgs: Vec<Id>,
}

// ---- Requests and responses ----

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LoginResponse {
    pub token: String,
    pub user: User,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MeResponse {
    pub user: User,
    pub orgs: Vec<Org>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CreateUserRequest {
    pub username: String,
    pub display_name: Option<String>,
    pub password: String,
    #[serde(default)]
    pub is_admin: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct UpdateUserRequest {
    pub display_name: Option<String>,
    pub password: Option<String>,
    pub is_admin: Option<bool>,
    pub disabled: Option<bool>,
    /// `true` removes the user's linked GitHub account.
    #[serde(default)]
    pub unlink_github: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

/// Hands over a GitHub sign-in that came back to a browser client: the
/// one-time ticket from the address `#/auth/github?ticket=…`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GithubFinishRequest {
    pub ticket: String,
}

/// Asks whether a GitHub sign-in started by a desktop app has finished.
/// `poll` is the secret whose SHA-256 (hex) the app put in the start address.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GithubPollRequest {
    pub poll: String,
}

/// Starts linking the signed-in user's GitHub account. A browser client
/// gives the address to come back to; a desktop app gives none and is shown
/// a "you can close this window" page.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct GithubLinkRequest {
    #[serde(default, rename = "return")]
    pub return_to: Option<String>,
}

/// The GitHub address to open to approve a link.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GithubLinkResponse {
    pub url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CreateOrgRequest {
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AddMemberRequest {
    pub user_id: Id,
    pub role: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct CreatePageRequest {
    pub parent_id: Option<Id>,
    pub title: Option<String>,
    pub markdown: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct UpdatePageRequest {
    pub title: Option<String>,
    /// `Some("")` clears the icon.
    pub icon: Option<String>,
    /// Whether the page opens on its whiteboard.
    #[serde(default)]
    pub whiteboard: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct MovePageRequest {
    /// New parent; `None` moves the page to the top level.
    pub parent_id: Option<Id>,
    /// Place the page directly after this sibling; `None` puts it first
    /// unless `append` is set.
    pub after_id: Option<Id>,
    /// Place the page after the parent's last child.
    #[serde(default)]
    pub append: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CreateTokenRequest {
    pub name: String,
    /// See [`ApiToken::orgs`].
    #[serde(default)]
    pub orgs: Vec<Id>,
}

/// Changes which organizations a token may reach.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct UpdateTokenRequest {
    pub orgs: Vec<Id>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CreateTokenResponse {
    pub token: String,
    pub info: ApiToken,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ApiError {
    pub error: String,
}

// ---- Organization graph ----

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GraphPage {
    pub id: Id,
    pub title: String,
    pub parent_id: Option<Id>,
}

/// A directed connection between two pages of an organization.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GraphEdge {
    pub from: Id,
    pub to: Id,
    /// `parent` (from parent to child), `wikilink`, `board_edge` or `board_card`.
    pub kind: String,
    pub label: Option<String>,
    /// The page whose whiteboard holds the connection, for board kinds.
    pub board: Option<Id>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct OrgGraph {
    pub pages: Vec<GraphPage>,
    pub edges: Vec<GraphEdge>,
}

/// A deleted page that can still be restored.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TrashedPage {
    pub id: Id,
    pub title: String,
    pub deleted_at: i64,
}

/// How long a page stays in the trash before it is deleted for good.
pub const TRASH_KEEP_DAYS: i64 = 30;
pub const TRASH_KEEP_MS: i64 = TRASH_KEEP_DAYS * 86_400_000;

/// An organization's trash (`GET /api/orgs/{org}/trash`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Trash {
    /// Most recently deleted first.
    pub pages: Vec<TrashedPage>,
    /// Days a page stays before it is deleted for good.
    pub keep_days: i64,
    /// Whether the user may delete pages for good now: owners and
    /// administrators; anyone who can open the organization may restore.
    pub can_delete: bool,
}

/// Someone who has a page open right now.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Viewer {
    pub id: Id,
    pub name: String,
}

/// How a page is shared by public link.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ShareInfo {
    /// The link's token, when this page itself is shared.
    pub token: Option<String>,
    /// The nearest shared page above this one, whose link also shows this page.
    pub inherited_from: Option<PageBrief>,
    /// How many pages a link on this page shows: the page and all its sub-pages.
    pub page_count: usize,
}

/// What a public link shows: a page and everything below it, or a whole
/// published organization. Read-only.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SharedTree {
    /// The page shared; for a whole organization, its first top-level page
    /// (empty when it has none).
    pub root_id: Id,
    pub pages: Vec<PageMeta>,
    /// The organization's name when the link publishes all of it.
    #[serde(default)]
    pub title: Option<String>,
    /// The link covers the whole organization, new pages included.
    #[serde(default)]
    pub whole_org: bool,
}

/// Whether an organization is published as documentation.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct OrgPublication {
    /// The public link's token while it is published.
    pub token: Option<String>,
    /// Whether the asking user may publish or unpublish it: administrators
    /// and the organization's owners.
    #[serde(default)]
    pub can_change: bool,
    /// How many pages it shows.
    #[serde(default)]
    pub page_count: usize,
}

/// One page seen through a public link.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SharedPage {
    pub meta: PageMeta,
    /// The page document (text and whiteboard), base64-encoded.
    pub snapshot: String,
    /// Relations to other pages of the same link; anything else is left out.
    pub relations: PageRelations,
}

/// What every ClownNotes server reports as its name in [`ServerInfo`].
pub const SERVER_NAME: &str = "clownnotes";

/// Answer of `GET /api/info`, which lets a client check a server address.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    /// Whether people can sign in with GitHub here.
    #[serde(default)]
    pub github: bool,
}

// ---- Uploaded files ----

/// A file uploaded to an organization: an image, a video or anything else.
/// Notes refer to it as `/api/blobs/<id>/<name>`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BlobInfo {
    pub id: Id,
    pub org_id: Id,
    pub name: String,
    /// Media type, e.g. `image/png`.
    pub mime: String,
    pub size: i64,
    pub created_at: i64,
    /// Display name of whoever uploaded it, if that account still exists.
    pub created_by: Option<String>,
    /// Live pages whose note or whiteboard refers to the file; filled in
    /// for administrators.
    #[serde(default)]
    pub used_in: Vec<PageBrief>,
    /// Pages in the trash that refer to it: restoring them needs the file.
    #[serde(default)]
    pub in_trash: Vec<PageBrief>,
}

/// Deletes several files of an organization at once.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DeleteBlobsRequest {
    pub ids: Vec<Id>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DeleteBlobsResponse {
    /// How many were deleted (ids not found are skipped).
    pub deleted: usize,
}

impl BlobInfo {
    /// The path notes use for the file, relative to the server.
    pub fn path(&self) -> String {
        blob_path(&self.id, &self.name)
    }

    /// Whether nothing refers to it, not even a page in the trash. (Saved
    /// versions in page history are not counted.)
    pub fn unused(&self) -> bool {
        self.used_in.is_empty() && self.in_trash.is_empty()
    }
}

/// The path of an uploaded file, with a name that keeps its extension.
pub fn blob_path(id: &str, name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '-' })
        .collect();
    let name = name.trim_matches('-');
    format!("{BLOB_PREFIX}{id}/{}", if name.is_empty() { "file" } else { name })
}

/// Where uploaded files are served, followed by the file's id.
pub const BLOB_PREFIX: &str = "/api/blobs/";

/// The id of an uploaded file from a path or address that points at one.
pub fn blob_id_of(url: &str) -> Option<&str> {
    let start = url.find(BLOB_PREFIX)? + BLOB_PREFIX.len();
    let id = url[start..].split(['/', '?', '#']).next()?;
    (!id.is_empty()).then_some(id)
}

/// How much an organization stores.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OrgStorage {
    pub org: Org,
    pub files: i64,
    pub bytes: i64,
    pub pages: i64,
}

/// A short-lived address that opens a file without signing in, for handing
/// to a browser or media player.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BlobTicket {
    /// Server-relative path including the ticket.
    pub path: String,
}

// ---- Page history ----

/// A saved state of a page that it can be rolled back to.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PageVersion {
    pub id: Id,
    /// When the page was last changed before this state was saved.
    pub created_at: i64,
    /// Who made the changes that led to this state.
    pub editors: Vec<String>,
    /// Characters in the note.
    pub chars: usize,
    /// Items on the whiteboard: cards and lines.
    pub board_items: usize,
    /// Why it was saved: `edit` (before a later burst of edits) or `restore`
    /// (before rolling back).
    pub reason: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PageVersionDetail {
    pub version: PageVersion,
    pub markdown: String,
    pub board: Board,
}

// ---- Import ----

/// What an import brought in.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ImportReport {
    /// The organization the pages went into.
    pub org: Option<Org>,
    pub pages: usize,
    pub files: usize,
    /// Things that could not be brought over as they were.
    pub warnings: Vec<String>,
}
