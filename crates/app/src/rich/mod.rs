//! The note editor: markdown shown and edited formatted.

mod editor;
mod element;
mod embed;
mod math;
pub mod model;

pub use embed::Around;
pub use editor::{Caret, PeerCaret, RichEditor, TextMark, RichEvent, bind_keys, render_static};
