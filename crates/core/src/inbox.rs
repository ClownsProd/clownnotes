//! What a person is told about: being named, answered, or commented to.

use serde::{Deserialize, Serialize};

use crate::model::{Id, Viewer};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    /// Named in a note, on a whiteboard card or in a comment.
    Mention,
    /// Given a task, in a note or on a whiteboard card.
    Task,
    /// Someone wrote in a thread this person wrote in.
    Reply,
    /// Someone commented on a page this person made.
    Comment,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Notice {
    pub id: Id,
    pub kind: NoticeKind,
    /// Who did it; "Former member" when the account is gone.
    pub actor: Viewer,
    pub org_id: Id,
    pub page_id: Id,
    pub page_title: String,
    /// The comment thread it is about, if it is about one.
    #[serde(default)]
    pub thread_id: Option<Id>,
    /// The comment, or the line of the note, as markdown; empty when the
    /// line has changed since.
    pub text: String,
    pub created_at: i64,
    pub read: bool,
}

/// `GET /api/inbox`, the newest first.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Inbox {
    pub notices: Vec<Notice>,
    pub unread: usize,
}

/// `POST /api/inbox/read`: marks these as read, or everything.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ReadNotices {
    #[serde(default)]
    pub ids: Vec<Id>,
    #[serde(default)]
    pub all: bool,
}
