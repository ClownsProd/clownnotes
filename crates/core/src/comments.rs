//! Comments on a page: threads about the page, a piece of its note or a card
//! on its whiteboard.

use serde::{Deserialize, Serialize};

use crate::model::{Id, Viewer};

/// The longest comment, in bytes.
pub const MAX_COMMENT: usize = 20_000;
/// How much of the text a thread is about is kept with it, in characters.
pub const MAX_QUOTE: usize = 1_000;

/// What a thread is about.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "on", rename_all = "snake_case")]
pub enum Anchor {
    Page,
    /// A piece of the note: the places of its first and last characters, see
    /// `PageDoc::anchor_text`, and its markdown when the thread was started.
    Text { start: String, end: String, quote: String },
    /// A card on the whiteboard.
    Card { node: Id },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Comment {
    pub id: Id,
    /// "Former member" when the account is gone.
    pub author: Viewer,
    /// The name of the API token it was written with, if it was.
    #[serde(default)]
    pub via_token: Option<String>,
    /// Markdown.
    pub body: String,
    pub created_at: i64,
    #[serde(default)]
    pub edited_at: Option<i64>,
}

/// A comment and the replies to it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Thread {
    pub id: Id,
    pub page_id: Id,
    pub anchor: Anchor,
    /// Who resolved it and when, if someone did.
    #[serde(default)]
    pub resolved_by: Option<Viewer>,
    #[serde(default)]
    pub resolved_at: Option<i64>,
    /// Oldest first; never empty.
    pub comments: Vec<Comment>,
}

/// A page's threads (`GET /api/pages/{id}/threads`), oldest first.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PageThreads {
    pub threads: Vec<Thread>,
    /// Whether the user may delete anyone's comments: owners and
    /// administrators. Everyone may delete their own.
    pub can_delete: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NewThread {
    pub anchor: Anchor,
    pub body: String,
}

/// A reply, or a comment's new text.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CommentBody {
    pub body: String,
}
