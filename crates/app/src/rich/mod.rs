//! The note editor: markdown shown and edited formatted.

mod editor;
mod element;
mod math;
pub mod model;

pub use editor::{Caret, RichEditor, RichEvent, bind_keys, render_static};
