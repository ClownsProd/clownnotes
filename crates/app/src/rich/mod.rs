//! The note editor: markdown shown and edited formatted.

mod editor;
mod element;
pub mod model;

pub use editor::{Caret, RichEditor, RichEvent, bind_keys, render_static};
