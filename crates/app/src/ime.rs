//! What an on-screen keyboard is about to rewrite.
//!
//! Android keyboards go back to a word already written, to correct it or to
//! go on with it, by starting a composition over that word. The browser
//! says which text the composition replaces in `compositionstart`, but GPUI
//! hands the editor only the composed text, which the editor would then add
//! after the word instead of in its place, writing the word twice. This
//! keeps that text for the editor.
//!
//! A tap elsewhere while a word is being composed must also end that
//! composition, as it does in any text field: GPUI leaves the hidden field
//! the keyboard types into alone during a composition, so the keyboard would
//! go on composing the old word and the editor would write all of it again
//! at the new caret.

#[cfg(target_family = "wasm")]
mod platform {
    use std::cell::RefCell;

    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::closure::Closure;

    thread_local! {
        static REPLACED: RefCell<Option<String>> = const { RefCell::new(None) };
        static COMPOSING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// The pointer pressed, and where.
        static PRESS: std::cell::Cell<Option<(i32, f64, f64)>> = const { std::cell::Cell::new(None) };
    }

    /// How far a finger may move and still tap.
    const TAP_SLOP: f64 = 12.;

    pub fn install() {
        let Some(document) = web_sys::window().and_then(|w| w.document()) else { return };
        // Captured on the document, so this runs before GPUI's own handlers.
        let start = Closure::<dyn FnMut(web_sys::CompositionEvent)>::new(|event: web_sys::CompositionEvent| {
            let data = event.data().filter(|data| !data.is_empty());
            REPLACED.with(|replaced| *replaced.borrow_mut() = data);
            COMPOSING.with(|composing| composing.set(true));
        });
        let end = Closure::<dyn FnMut(web_sys::Event)>::new(|_: web_sys::Event| {
            REPLACED.with(|replaced| replaced.borrow_mut().take());
            COMPOSING.with(|composing| composing.set(false));
        });
        let down = Closure::<dyn FnMut(web_sys::PointerEvent)>::new(|event: web_sys::PointerEvent| {
            let press = (event.pointer_id(), f64::from(event.client_x()), f64::from(event.client_y()));
            PRESS.with(|cell| cell.set(Some(press)));
        });
        let up = Closure::<dyn FnMut(web_sys::PointerEvent)>::new(|event: web_sys::PointerEvent| {
            let Some((id, x, y)) = PRESS.with(|cell| cell.take()) else { return };
            let moved = (f64::from(event.client_x()) - x).hypot(f64::from(event.client_y()) - y);
            if id == event.pointer_id() && moved <= TAP_SLOP && COMPOSING.with(|composing| composing.get()) {
                end_composition();
            }
        });
        let capture = |kind: &str, listener: &wasm_bindgen::JsValue| {
            let _ = document.add_event_listener_with_callback_and_bool(kind, listener.unchecked_ref(), true);
        };
        capture("compositionstart", start.as_ref());
        capture("compositionend", end.as_ref());
        capture("pointerdown", down.as_ref());
        capture("pointerup", up.as_ref());
        start.forget();
        end.forget();
        down.forget();
        up.forget();
    }

    /// Ends the keyboard's composition by taking focus from the field it
    /// types into and giving it straight back; every browser commits a
    /// composition when its field loses focus. This runs while the tap is
    /// still being handled, before GPUI moves the caret, so the word is
    /// committed where it was written, and as part of the tap, so the
    /// keyboard may stay up.
    fn end_composition() {
        let Some(field) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.active_element())
            .and_then(|e| e.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
        else {
            return;
        };
        let _ = field.blur();
        let options = web_sys::FocusOptions::new();
        options.set_prevent_scroll(true);
        let _ = field.focus_with_options(&options);
        COMPOSING.with(|composing| composing.set(false));
    }

    /// Firefox says in `compositionstart` which text a composition takes
    /// up, and says nothing when there is none.
    pub fn reports_replaced() -> bool {
        web_sys::window()
            .and_then(|w| w.navigator().user_agent().ok())
            .is_some_and(|agent| agent.contains("Firefox/"))
    }

    pub fn take_replaced() -> Option<String> {
        REPLACED.with(|replaced| replaced.borrow_mut().take())
    }

    pub fn touch_keyboard() -> bool {
        web_sys::window().is_some_and(|w| w.navigator().max_touch_points() > 0)
    }
}

#[cfg(not(target_family = "wasm"))]
mod platform {
    pub fn take_replaced() -> Option<String> {
        None
    }

    pub fn touch_keyboard() -> bool {
        false
    }

    pub fn reports_replaced() -> bool {
        false
    }
}

#[cfg(target_family = "wasm")]
pub use platform::install;

/// The text a composition starting with `composed` replaces, as byte
/// offsets into `text`, whose caret is at `caret`: the word around the
/// caret, when the keyboard is composing over a word already written.
pub fn composition_range(text: &str, caret: usize, composed: &str) -> Option<std::ops::Range<usize>> {
    let (before, after) = text.split_at(caret);
    if let Some(replaced) = platform::take_replaced() {
        if let Some(start) = before.strip_suffix(replaced.as_str()).map(str::len) {
            return Some(start..caret);
        }
        if before.len() + after.len() >= replaced.len() {
            // The replaced text runs on past the caret.
            for start in (0..=caret).rev().filter(|&ix| text.is_char_boundary(ix)) {
                if text[start..].starts_with(replaced.as_str()) && start + replaced.len() >= caret {
                    return Some(start..start + replaced.len());
                }
            }
        }
        return None;
    }
    // Not every browser says what is replaced. A keyboard composing anew
    // starts from one letter; one taking up a word already written starts
    // from that whole word, so a composition that repeats the word at the
    // caret takes its place.
    if !platform::touch_keyboard() || platform::reports_replaced() {
        return None;
    }
    word_at(before, after, composed)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '\'' || c == '’'
}

fn word_at(before: &str, after: &str, composed: &str) -> Option<std::ops::Range<usize>> {
    let start = before.char_indices().rev().take_while(|(_, c)| is_word(*c)).last().map_or(before.len(), |(ix, _)| ix);
    let tail = after.char_indices().find(|(_, c)| !is_word(*c)).map_or(after.len(), |(ix, _)| ix);
    let head = &before[start..];
    let whole = format!("{head}{}", &after[..tail]);
    if head.is_empty() && tail == 0 || composed.chars().count() < 2 {
        return None;
    }
    if composed.starts_with(&whole) {
        Some(start..before.len() + tail)
    } else if !head.is_empty() && composed.starts_with(head) {
        Some(start..before.len())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::word_at;

    #[test]
    fn a_composition_repeating_the_word_at_the_caret_replaces_it() {
        assert_eq!(word_at("Hello wor", "", "wor"), Some(6..9));
        assert_eq!(word_at("Hello wor", "", "world"), Some(6..9));
        assert_eq!(word_at("Hello wor", " there", "worlds"), Some(6..9));
        assert_eq!(word_at("Hello wo", "rd there", "word"), Some(6..10));
        assert_eq!(word_at("Hello wo", "rd there", "words"), Some(6..10));
        assert_eq!(word_at("Hello wor", "", "w"), None);
        assert_eq!(word_at("Hello ", "", "wo"), None);
        assert_eq!(word_at("Hello wor", "", "xy"), None);
        assert_eq!(word_at("don’t", "", "don’ts"), Some(0..7));
    }
}
