//! Shared data model for ClownNotes.
//!
//! This crate is compiled into both the server and the GPUI client (native and
//! wasm), so it holds everything the two must agree on: API types, the sync
//! protocol, the page document schema and the link syntax.

pub mod comments;
pub mod inbox;
pub mod derive;
pub mod doc;
pub mod export;
pub mod links;
pub mod model;
pub mod proto;
pub mod search;
pub mod tasks;
pub mod tree;
pub mod workspace_doc;

pub use doc::{Board, BoardEdge, BoardNode, NodeKind, PageDoc};
pub use model::*;
