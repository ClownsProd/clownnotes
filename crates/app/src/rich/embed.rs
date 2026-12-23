//! Another page shown in place, `![[Page]]` on a line of its own.

use std::rc::Rc;

use clown_core::Id;
use clown_core::links::PAGE_SCHEME;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::editor::static_blocks;
use crate::embeds::{self, Shown, Target};

type Lucide = gpui_kit::assets::IconName;

/// How many pages deep embeds inside embeds are shown.
const LEVELS: usize = 3;
/// An embed higher than `FOLD_ABOVE` is cut to `FOLDED` until all is asked for.
/// In rems, so that it follows a whiteboard's zoom.
const FOLDED: Rems = rems(25.);
const FOLD_ABOVE: Rems = rems(30.);

/// Opens a link of the note.
pub type OpenLink = Rc<dyn Fn(&str, &mut App)>;

/// Where a note is shown, for the pages embedded in it.
#[derive(Clone, Default)]
pub struct Around {
    /// The page the note belongs to, if it is a page's.
    pub page: Option<Id>,
    /// The embedded pages it is shown in, the outermost first.
    pub inside: Vec<Id>,
    /// What a click on an embedded page's name does; None where the click is
    /// for what the note is on, such as a card.
    pub open: Option<OpenLink>,
}

impl Around {
    /// Whether `id` can be shown here: not in itself, nor too deep.
    fn shows(&self, id: &str) -> bool {
        self.inside.len() < LEVELS && self.page.as_deref() != Some(id) && !self.inside.iter().any(|above| above == id)
    }

    fn within(&self, id: &str) -> Self {
        let mut around = self.clone();
        around.inside.push(id.to_owned());
        around
    }
}

#[derive(Default)]
struct Fold {
    /// It is higher than what is shown folded.
    tall: bool,
    open: bool,
}

#[derive(IntoElement)]
pub struct EmbedView {
    id: ElementId,
    url: String,
    alt: String,
    around: Around,
}

impl EmbedView {
    pub fn new(id: ElementId, url: &str, alt: &str, around: &Around) -> Self {
        Self { id, url: url.to_owned(), alt: alt.to_owned(), around: around.clone() }
    }
}

impl RenderOnce for EmbedView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme().clone();
        // Seen on a card's ground too.
        let edge = theme.muted_foreground.opacity(0.25);
        let written = self.url.strip_prefix("wiki:").filter(|_| self.alt.is_empty()).unwrap_or(&self.alt).replace('#', " › ");
        let line = |text: String| div().text_size(rems(0.8125)).text_color(theme.muted_foreground).child(text);
        let frame = div().id(self.id.clone()).w_full().min_w_0().rounded(rems(0.5)).border_1().border_color(edge);
        let page = match embeds::target(&self.url, cx) {
            Target::Page(page) => page,
            Target::Missing => {
                return frame.px(rems(0.75)).py(rems(0.5)).child(line(format!("“{written}” is not a page you can open here")));
            }
            Target::Unknown => return frame.px(rems(0.75)).py(rems(0.5)).child(line("Loading…".into())),
        };

        let section = embeds::section_of(&self.url);
        let name = match section {
            Some(section) => format!("{} › {section}", page.title),
            None => page.title.clone(),
        };
        let shows = self.around.shows(&page.id);
        let header = h_flex()
            .id("embed-name")
            .w_full()
            .min_w_0()
            .px(rems(0.75))
            .py(rems(0.375))
            .gap(rems(0.375))
            .text_size(rems(0.8125))
            .text_color(theme.muted_foreground)
            .child(Icon::new(if page.whiteboard { Lucide::Workflow } else { Lucide::FileText }).size(rems(0.875)).flex_shrink_0())
            .child(div().min_w_0().truncate().child(name))
            .when_some(self.around.open.clone(), |this, open| {
                let link = format!("{PAGE_SCHEME}{}", page.id);
                this.cursor_pointer()
                    .hover(|style| style.text_color(theme.link))
                    // The press is not for the block, which it would select.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| open(&link, cx))
            });
        // A whiteboard is opened, not shown; so is a page already shown
        // around this place, which would go on for ever.
        if page.whiteboard || !shows {
            return frame.child(header);
        }

        let within = self.around.within(&page.id);
        let body = match embeds::note(&page.id, cx) {
            Shown::Loading => line("Loading…".into()).into_any_element(),
            Shown::Failed => line("This page could not be loaded".into()).into_any_element(),
            Shown::Ready(blocks) => {
                let part = match section {
                    Some(section) => embeds::section(&blocks, section),
                    None => Some(&blocks[..]),
                };
                match part {
                    Some(part) if part.iter().all(|block| block.is_empty_paragraph()) => {
                        line("This page is empty".into()).into_any_element()
                    }
                    Some(part) => static_blocks(part, &within, cx),
                    None => line("There is no such heading on this page".into()).into_any_element(),
                }
            }
        };
        let body = div().w_full().flex_shrink_0().px(rems(0.75)).pb(rems(0.5)).child(body);
        let frame = frame.child(div().border_b_1().border_color(edge).mb(rems(0.375)).child(header));
        // What is inside a folded page needs no fold of its own.
        if !self.around.inside.is_empty() {
            return frame.child(body);
        }

        let fold = window.use_keyed_state((self.id.clone(), "fold"), cx, |_, _| Fold::default());
        let (tall, open) = (fold.read(cx).tall, fold.read(cx).open);
        let measured = fold.clone();
        let limit = FOLD_ABOVE.to_pixels(window.rem_size());
        frame
            .child(
                v_flex()
                    .w_full()
                    .when(tall && !open, |this| this.max_h(FOLDED).overflow_hidden())
                    .on_children_prepainted(move |bounds, _, cx| {
                        let tall = bounds.first().is_some_and(|bounds| bounds.size.height > limit);
                        if measured.read(cx).tall != tall {
                            // Not while the window is being drawn.
                            let fold = measured.clone();
                            cx.defer(move |cx| {
                                fold.update(cx, |fold, cx| {
                                    fold.tall = tall;
                                    cx.notify();
                                })
                            });
                        }
                    })
                    .child(body),
            )
            .when(tall, |this| {
                this.child(
                    h_flex()
                        .px(rems(0.375))
                        .py(rems(0.25))
                        .border_t_1()
                        .border_color(edge)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(Button::new("embed-all").ghost().xsmall().label(if open { "Show less" } else { "Show all" }).on_click(
                            move |_, _, cx| {
                                cx.stop_propagation();
                                fold.update(cx, |fold, cx| {
                                    fold.open = !fold.open;
                                    cx.notify();
                                })
                            },
                        )),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::Around;

    #[test]
    fn a_page_is_not_shown_in_itself_nor_too_deep() {
        let note = Around { page: Some("a".into()), ..Default::default() };
        assert!(!note.shows("a"), "a page embedding itself");
        let b = note.within("b");
        assert!(note.shows("b") && b.shows("c"));
        assert!(!b.shows("a") && !b.shows("b"), "two pages embedding each other");
        let deep = b.within("c").within("d");
        assert!(b.within("c").shows("d") && !deep.shows("e"));
        // A note on a card is not the page's own.
        assert!(Around::default().shows("a"));
    }
}
