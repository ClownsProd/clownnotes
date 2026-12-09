//! Types exchanged over the REST API.

use serde::{Deserialize, Serialize};

pub type Id = String;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct User {
    pub id: Id,
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub disabled: bool,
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
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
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

/// What a public link shows: a page and everything below it. Read-only.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SharedTree {
    pub root_id: Id,
    pub pages: Vec<PageMeta>,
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
}
