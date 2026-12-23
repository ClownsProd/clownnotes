//! The realtime sync protocol, carried as JSON text frames over a WebSocket.
//!
//! Page content is a CRDT document: the client subscribes to a page, receives
//! a snapshot, then both sides exchange incremental updates. Tree changes
//! (create, rename, move, delete) are made over REST and announced here so
//! every open client refreshes its sidebar.

use serde::{Deserialize, Serialize};

use crate::model::{Id, Viewer};

/// Where a person is on a page, for showing it to the others there. Never
/// stored.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "in", rename_all = "snake_case")]
pub enum CursorAt {
    /// In the page's note: the caret is at `head`, and the text from
    /// `anchor` to it is selected. See `PageDoc::cursor_at`.
    Note { anchor: String, head: String },
    /// On the whiteboard, in its own coordinates, with the ids of the cards,
    /// connectors and drawings selected.
    Board { pointer: Option<(f64, f64)>, selected: Vec<Id> },
    /// Writing in a card, at these bytes of its text.
    Card { node: Id, anchor: usize, head: usize },
}

impl CursorAt {
    /// Whether it is of a size a person's cursor can have.
    pub fn is_sensible(&self) -> bool {
        const ID: usize = 100;
        const PLACE: usize = 400;
        match self {
            CursorAt::Note { anchor, head } => anchor.len() <= PLACE && head.len() <= PLACE,
            CursorAt::Board { pointer, selected } => {
                pointer.is_none_or(|(x, y)| x.is_finite() && y.is_finite())
                    && selected.len() <= MAX_SELECTED
                    && selected.iter().all(|id| id.len() <= ID)
            }
            CursorAt::Card { node, .. } => node.len() <= ID,
        }
    }
}

/// How many selected things a cursor may name.
pub const MAX_SELECTED: usize = 200;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Start receiving a page's document.
    Subscribe { page: Id },
    Unsubscribe { page: Id },
    /// A CRDT update produced locally, base64-encoded.
    Update { page: Id, data: String },
    /// Where this person is on a page they are subscribed to; `None` when
    /// nowhere in particular.
    Cursor { page: Id, at: Option<CursorAt> },
    /// Start receiving tree-change notices for an organization.
    WatchOrg { org: Id },
    Ping,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    /// The full document, sent once after `Subscribe`.
    Snapshot { page: Id, data: String },
    /// An update made by another client or by the server.
    Update { page: Id, data: String },
    /// The organization's page tree changed; refetch it.
    TreeChanged { org: Id },
    /// A page's relations changed (links or whiteboard edges were reindexed).
    RelationsChanged { page: Id },
    /// A page's note or whiteboard changed; for those who show it without
    /// having it open. Sent at most every few seconds.
    PageChanged { page: Id },
    /// Comments on a page were written, changed or resolved.
    CommentsChanged { page: Id },
    /// Tasks on the organization's pages were written, changed or ticked.
    TasksChanged { org: Id },
    /// There is something new in this person's inbox, or it was read.
    InboxChanged,
    /// Who has a page open, sent to everyone subscribed to it when that changes.
    Presence { page: Id, viewers: Vec<Viewer> },
    /// Where someone else is on a page. A person has one for each window
    /// they have it open in, told apart by `connection`.
    Cursor { page: Id, connection: u64, viewer: Viewer, at: Option<CursorAt> },
    Error { message: String },
    Pong,
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn b64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Decodes standard base64; returns `None` on malformed input.
pub fn b64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let last = bytes.len() / 4;
    for (i, chunk) in bytes.chunks(4).enumerate() {
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && i + 1 != last) {
            return None;
        }
        let mut n = 0u32;
        for &c in &chunk[..4 - pad] {
            n = n << 6 | value(c)?;
        }
        n <<= 6 * pad as u32;
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips() {
        for len in 0..40usize {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(b64_decode(&b64_encode(&data)).as_deref(), Some(data.as_slice()));
        }
        assert_eq!(b64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(b64_decode("aGVsbG8=").unwrap(), b"hello");
        assert!(b64_decode("a=bc").is_none());
        assert!(b64_decode("abc").is_none());
    }
}
