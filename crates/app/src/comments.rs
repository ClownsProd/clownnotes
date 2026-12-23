//! The comments panel of a page: its threads, and writing in them. Where a
//! thread belongs on the page is worked out by the page (`PageView`), which
//! also tints the text and marks the cards that are commented on.

use std::cmp::Ordering;
use std::collections::HashMap;

use clown_core::comments::{Anchor, Comment, CommentBody, NewThread, PageThreads, Thread};
use clown_core::links::mentions;
use clown_core::search::Query;
use clown_core::tasks::{PageTask, find, last_for};
use clown_core::{BoardNode, Id};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{Api, NetError, NetResult};
use crate::page::{Mode, PageEvent, PageView};
use crate::rich::{Caret, RichEditor, RichEvent, TextMark, model};
use crate::ui::{self, Scaled};
use crate::theme;

/// The size of comments' text, against the note's.
const SMALL: f32 = 0.875;

pub enum CommentsEvent {
    /// The threads, or the one looked at, changed.
    Changed,
    /// A thread was clicked: show what it is about.
    Show(Id),
    OpenLink(String),
    Close,
    Failed(NetError),
}

/// A place on a page to go to.
#[derive(Clone, Debug, PartialEq)]
pub enum Spot {
    Thread(Id),
    /// Where the page first names this person.
    Mention(Id),
    /// Where the page says what was searched for.
    Words(Query),
    /// A task, in the note or on a card.
    Task(PageTask),
    /// The last open task of this person.
    TaskOf(Id),
}

/// Where on the page a thread belongs.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    Page,
    /// At this byte of the note.
    Text(usize),
    /// On a card: its place among them, and what is on it.
    Card(usize, String),
    /// What it was about is not there any more.
    Gone,
}

impl Place {
    /// The order of the panel: the page, its text, its cards, and the rest.
    fn order(&self, other: &Self) -> Ordering {
        let rank = |place: &Self| match place {
            Place::Page => (0, 0),
            Place::Text(at) => (1, *at),
            Place::Card(ix, _) => (2, *ix),
            Place::Gone => (3, 0),
        };
        rank(self).cmp(&rank(other))
    }
}

/// What is being written.
#[derive(Clone, PartialEq)]
enum Draft {
    Thread(Anchor),
    Reply(Id),
    Edit { thread: Id, comment: Id },
}

pub struct CommentsView {
    api: Api,
    page_id: Id,
    /// The signed-in user.
    me: Id,
    threads: Vec<Thread>,
    can_delete: bool,
    /// Whether the server has comments; an older one does not.
    known: bool,
    places: HashMap<Id, Place>,
    /// The comments' texts, each an editor that only shows, so that links
    /// can be followed and words copied.
    bodies: HashMap<Id, (String, Entity<RichEditor>, Subscription)>,
    /// The thread being looked at.
    picked: Option<Id>,
    draft: Option<Draft>,
    composer: Entity<RichEditor>,
    sending: bool,
    show_resolved: bool,
    scroll: ScrollHandle,
    _composer_events: Subscription,
}

impl EventEmitter<CommentsEvent> for CommentsView {}

impl CommentsView {
    pub fn new(api: Api, page_id: Id, me: Id, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| {
            let mut editor = RichEditor::new(window, cx);
            editor.composes = true;
            editor.empty_text = "Write a comment…".into();
            editor
        });
        let _composer_events = cx.subscribe_in(&composer, window, |this, _, event: &RichEvent, window, cx| match event {
            RichEvent::Submit => this.send(window, cx),
            RichEvent::Changed => cx.notify(),
            _ => {}
        });
        let mut this = Self {
            api,
            page_id,
            me,
            threads: Vec::new(),
            can_delete: false,
            known: false,
            places: HashMap::new(),
            bodies: HashMap::new(),
            picked: None,
            draft: None,
            composer,
            sending: false,
            show_resolved: false,
            scroll: ScrollHandle::new(),
            _composer_events,
        };
        this.reload(window, cx);
        this
    }

    pub fn known(&self) -> bool {
        self.known
    }

    pub fn threads(&self) -> &[Thread] {
        &self.threads
    }

    pub fn open_count(&self) -> usize {
        self.threads.iter().filter(|thread| thread.resolved_at.is_none()).count()
    }

    pub fn picked(&self) -> Option<&Id> {
        self.picked.as_ref()
    }

    /// The piece of text a new thread is being written about.
    pub fn drafted(&self) -> Option<&Anchor> {
        match &self.draft {
            Some(Draft::Thread(anchor)) => Some(anchor),
            _ => None,
        }
    }

    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (api, page) = (self.api.clone(), self.page_id.clone());
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.get::<PageThreads>(&format!("/api/pages/{page}/threads")).await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(found) => {
                    this.known = true;
                    this.set_threads(found, window, cx);
                }
                Err(NetError::Unauthorized) => cx.emit(CommentsEvent::Failed(NetError::Unauthorized)),
                // An older server has none; and the page itself says when
                // there is no connection.
                Err(error) => log::warn!("comments: {error}"),
            });
        })
        .detach();
    }

    fn set_threads(&mut self, found: PageThreads, window: &mut Window, cx: &mut Context<Self>) {
        self.threads = found.threads;
        self.can_delete = found.can_delete;
        let mut old = std::mem::take(&mut self.bodies);
        for comment in self.threads.iter().flat_map(|thread| &thread.comments) {
            let kept = old.remove(&comment.id).filter(|(text, ..)| *text == comment.body);
            let body = kept.unwrap_or_else(|| {
                let editor = cx.new(|cx| {
                    let mut editor = RichEditor::new(window, cx);
                    editor.set_read_only(true, cx);
                    editor.set_markdown(&comment.body, Caret::Keep, cx);
                    editor
                });
                let events = cx.subscribe(&editor, |_, _, event: &RichEvent, cx| {
                    if let RichEvent::OpenLink(url) = event {
                        cx.emit(CommentsEvent::OpenLink(url.clone()));
                    }
                });
                (comment.body.clone(), editor, events)
            });
            self.bodies.insert(comment.id.clone(), body);
        }
        // What was being answered or looked at may have been deleted.
        let there = |id: &Id| self.threads.iter().any(|thread| thread.id == *id);
        if self.picked.as_ref().is_some_and(|id| !there(id)) {
            self.picked = None;
        }
        let lost = match &self.draft {
            Some(Draft::Reply(thread) | Draft::Edit { thread, .. }) => !there(thread),
            _ => false,
        };
        if lost {
            self.draft = None;
        }
        cx.emit(CommentsEvent::Changed);
        cx.notify();
    }

    /// Sets where on the page the threads belong now.
    pub fn set_places(&mut self, places: HashMap<Id, Place>, cx: &mut Context<Self>) {
        if self.places != places {
            self.places = places;
            cx.notify();
        }
    }

    fn place(&self, thread: &Thread) -> &Place {
        self.places.get(&thread.id).unwrap_or(&Place::Page)
    }

    /// Looks at a thread: one clicked in the note or on a card, or here.
    pub fn pick(&mut self, id: Option<Id>, cx: &mut Context<Self>) {
        if self.picked == id {
            return;
        }
        let resolved = |id: &Id| self.threads.iter().any(|t| t.id == *id && t.resolved_at.is_some());
        self.show_resolved |= id.as_ref().is_some_and(resolved);
        self.picked = id;
        // Brought into view once the list has been drawn with it.
        let ix = self.shown().iter().position(|thread| Some(&thread.id) == self.picked.as_ref());
        if let Some(ix) = ix {
            self.scroll.scroll_to_item(ix);
        }
        cx.emit(CommentsEvent::Changed);
        cx.notify();
    }

    /// The threads listed, in the order they are listed.
    fn shown(&self) -> Vec<&Thread> {
        let (mut open, mut resolved): (Vec<&Thread>, Vec<&Thread>) =
            self.threads.iter().partition(|thread| thread.resolved_at.is_none());
        open.sort_by(|a, b| self.place(a).order(self.place(b)));
        if self.show_resolved {
            // The last resolved first.
            resolved.sort_by_key(|thread| std::cmp::Reverse(thread.resolved_at));
            open.extend(resolved);
        }
        open
    }

    // ---- Writing ----

    /// Starts writing a new thread.
    pub fn start(&mut self, anchor: Anchor, window: &mut Window, cx: &mut Context<Self>) {
        self.picked = None;
        self.write(Draft::Thread(anchor), window, cx);
        self.scroll.set_offset(Point::default());
    }

    fn write(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        // Words not sent yet go along to where the writer went; an old
        // comment's do not.
        let text = match &draft {
            Draft::Edit { comment, .. } => self.bodies.get(comment).map(|(text, ..)| text.clone()),
            _ if matches!(self.draft, Some(Draft::Edit { .. })) => Some(String::new()),
            _ => None,
        };
        self.draft = Some(draft);
        self.composer.update(cx, |composer, cx| {
            if let Some(text) = text {
                composer.set_markdown(&text, Caret::Keep, cx);
            }
            composer.focus_end(window, cx);
        });
        cx.emit(CommentsEvent::Changed);
        cx.notify();
    }

    fn stop_writing(&mut self, cx: &mut Context<Self>) {
        self.draft = None;
        self.composer.update(cx, |composer, cx| composer.set_markdown("", Caret::Keep, cx));
        cx.emit(CommentsEvent::Changed);
        cx.notify();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.composer.read(cx).markdown().trim().to_owned();
        let Some(draft) = self.draft.clone().filter(|_| !self.sending && !body.is_empty()) else { return };
        self.sending = true;
        let (api, page) = (self.api.clone(), self.page_id.clone());
        cx.spawn_in(window, async move |this, cx| {
            let outcome: NetResult<Thread> = match draft {
                Draft::Thread(anchor) => {
                    api.post(&format!("/api/pages/{page}/threads"), &NewThread { anchor, body }).await
                }
                Draft::Reply(thread) => api.post(&format!("/api/threads/{thread}/comments"), &CommentBody { body }).await,
                Draft::Edit { comment, .. } => {
                    api.patch(&format!("/api/comments/{comment}"), &CommentBody { body }).await
                }
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.sending = false;
                match outcome {
                    Ok(thread) => {
                        this.stop_writing(cx);
                        this.picked = Some(thread.id);
                        this.reload(window, cx);
                    }
                    // What was written stays, to be sent again.
                    Err(error) => cx.emit(CommentsEvent::Failed(error)),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn resolve(&mut self, thread: Id, resolved: bool, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let what = if resolved { "resolve" } else { "reopen" };
            let outcome = api.post::<Thread>(&format!("/api/threads/{thread}/{what}"), &()).await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(_) => {
                    if resolved && this.picked.as_ref() == Some(&thread) {
                        this.picked = None;
                    }
                    this.reload(window, cx);
                }
                Err(error) => cx.emit(CommentsEvent::Failed(error)),
            });
        })
        .detach();
    }

    fn confirm_delete(&mut self, comment: Id, whole: bool, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, comment) = (view.clone(), comment.clone());
            alert
                .confirm()
                .title("Delete this comment?")
                .description(if whole {
                    "It is the only one in its thread, which goes with it. This cannot be undone."
                } else {
                    "The other comments beside it stay. This cannot be undone."
                })
                .ok_text("Delete comment")
                .on_ok(move |_, window, cx| {
                    let comment = comment.clone();
                    let _ = view.update(cx, |this, cx| this.delete(comment, window, cx));
                    true
                })
        });
    }

    fn delete(&mut self, comment: Id, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.delete(&format!("/api/comments/{comment}")).await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(()) => this.reload(window, cx),
                Err(error) => cx.emit(CommentsEvent::Failed(error)),
            });
        })
        .detach();
    }

    // ---- Rendering ----

    fn render_composer(&self, action: &'static str, cx: &mut Context<Self>) -> Div {
        let empty = self.composer.read(cx).markdown().trim().is_empty();
        v_flex()
            .gap_2()
            .child(
                div()
                    .id("comment-composer")
                    .px_2()
                    .py_1()
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().input)
                    .bg(cx.theme().background)
                    .child(Scaled::new(SMALL, self.composer.clone())),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("comment-send")
                            .primary()
                            .small()
                            .label(action)
                            .tooltip("Ctrl+Enter")
                            .disabled(empty || self.sending)
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    )
                    .child(
                        Button::new("comment-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.stop_writing(cx))),
                    ),
            )
    }

    /// What a thread is about, above it.
    fn render_about(&self, anchor: &Anchor, place: &Place, cx: &App) -> Option<Div> {
        let muted = cx.theme().muted_foreground;
        let words = |text: String, gone: bool| {
            div()
                .pl_2()
                .border_l_2()
                .border_color(theme::commented(true))
                .text_xs()
                .text_color(muted)
                .line_clamp(2)
                .when(gone, |this| this.line_through())
                .child(text)
        };
        let note = |text: &'static str| div().text_xs().text_color(muted).child(text);
        Some(match (anchor, place) {
            (Anchor::Page, _) => return None,
            (Anchor::Text { quote, .. }, Place::Gone) => {
                v_flex().gap_1().child(words(model::plain(quote), true)).child(note("On text that was removed"))
            }
            (Anchor::Text { quote, .. }, _) => words(model::plain(quote), false),
            (Anchor::Card { .. }, Place::Card(_, title)) => words(title.clone(), false),
            (Anchor::Card { .. }, _) => note("On a card that was removed"),
        })
    }

    fn render_comment(&self, thread: &Thread, comment: &Comment, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let editing = matches!(&self.draft, Some(Draft::Edit { comment: id, .. }) if *id == comment.id);
        let mine = comment.author.id == self.me;
        let mut when = ui::format_moment(comment.created_at);
        if comment.edited_at.is_some() {
            when.push_str(" · edited");
        }
        if let Some(token) = &comment.via_token {
            when.push_str(&format!(" · via {token}"));
        }
        let view = cx.entity();
        let (thread_id, id, whole) = (thread.id.clone(), comment.id.clone(), thread.comments.len() == 1);
        let menu = (mine || self.can_delete).then(|| {
            Button::new(SharedString::from(format!("comment-menu-{id}")))
                .ghost()
                .xsmall()
                .icon(IconName::Ellipsis)
                .dropdown_menu(move |menu, window, _| {
                    let (thread, comment) = (thread_id.clone(), id.clone());
                    let gone = id.clone();
                    menu.when(mine, |menu| {
                        menu.item(PopupMenuItem::new("Edit").on_click(window.listener_for(
                            &view,
                            move |this, _, window, cx| {
                                let draft = Draft::Edit { thread: thread.clone(), comment: comment.clone() };
                                this.write(draft, window, cx);
                            },
                        )))
                    })
                    .item(PopupMenuItem::new("Delete…").on_click(window.listener_for(
                        &view,
                        move |this, _, window, cx| this.confirm_delete(gone.clone(), whole, window, cx),
                    )))
                })
        });
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(ui::avatar(&comment.author, px(22.), cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().font_medium().truncate().child(comment.author.name.clone()))
                            .child(div().text_xs().text_color(muted).truncate().child(when)),
                    )
                    .children(menu),
            )
            .child(if editing {
                self.render_composer("Save", cx)
            } else {
                let body = self.bodies.get(&comment.id).map(|(_, body, _)| body.clone());
                div().children(body.map(|body| Scaled::new(SMALL, body)))
            })
    }

    fn render_thread(&self, thread: &Thread, cx: &mut Context<Self>) -> AnyElement {
        let picked = self.picked.as_ref() == Some(&thread.id);
        let resolved = thread.resolved_at.is_some();
        let answering = self.draft == Some(Draft::Reply(thread.id.clone()));
        let (id, reply, toggle) = (thread.id.clone(), thread.id.clone(), thread.id.clone());
        v_flex()
            .id(SharedString::from(format!("thread-{}", thread.id)))
            .gap_2()
            .p_2()
            .mb_2()
            .rounded_lg()
            .border_1()
            .border_color(if picked { cx.theme().primary } else { cx.theme().border })
            .bg(if resolved { cx.theme().muted } else { theme::card(cx) })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.pick(Some(id.clone()), cx);
                cx.emit(CommentsEvent::Show(id.clone()));
            }))
            .children(self.render_about(&thread.anchor, self.place(thread), cx))
            .children(thread.comments.iter().map(|comment| self.render_comment(thread, comment, cx)))
            .when_some(thread.resolved_by.as_ref(), |this, who| {
                this.child(
                    div().text_xs().text_color(cx.theme().muted_foreground).child(format!("Resolved by {}", who.name)),
                )
            })
            .child(if answering {
                self.render_composer("Reply", cx)
            } else {
                h_flex()
                    .gap_1()
                    .child(
                        Button::new(SharedString::from(format!("reply-{reply}")))
                            .ghost()
                            .xsmall()
                            .label("Reply")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.write(Draft::Reply(reply.clone()), window, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("resolve-{toggle}")))
                            .ghost()
                            .xsmall()
                            .icon(if resolved { Lucide::RotateCcw } else { Lucide::Check })
                            .label(if resolved { "Reopen" } else { "Resolve" })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.resolve(toggle.clone(), !resolved, window, cx);
                            })),
                    )
            })
            .into_any_element()
    }
}

impl Render for CommentsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let resolved = self.threads.len() - self.open_count();
        let threads: Vec<AnyElement> = self.shown().into_iter().map(|thread| self.render_thread(thread, cx)).collect();
        let writing = self.drafted().cloned().map(|anchor| {
            // Only a card's name is not known here.
            let about = match &anchor {
                Anchor::Page => Some(div().text_xs().text_color(muted).child("About this page")),
                Anchor::Card { .. } => Some(div().text_xs().text_color(muted).child("About the selected card")),
                Anchor::Text { .. } => self.render_about(&anchor, &Place::Page, cx),
            };
            v_flex()
                .gap_2()
                .p_2()
                .mb_2()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().primary)
                .bg(theme::card(cx))
                .children(about)
                .child(self.render_composer("Comment", cx))
        });
        let nothing = threads.is_empty() && writing.is_none();
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .px_3()
                    .h(px(40.))
                    .flex_shrink_0()
                    .gap_1()
                    .child(div().flex_1().text_sm().font_semibold().child("Comments"))
                    .child(
                        Button::new("comment-page")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::MessageSquarePlus)
                            .tooltip("Comment on this page")
                            .on_click(cx.listener(|this, _, window, cx| this.start(Anchor::Page, window, cx))),
                    )
                    .child(
                        Button::new("comments-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Close")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(CommentsEvent::Close))),
                    ),
            )
            .child(div().px_3().children(writing))
            .child(
                v_flex()
                    .id("threads")
                    .flex_1()
                    .min_h_0()
                    .px_3()
                    .pb_4()
                    .track_scroll(&self.scroll)
                    .overflow_y_scroll()
                    .vertical_scrollbar(&self.scroll)
                    .children(threads)
                    .when(nothing, |this| {
                        this.child(div().py_2().text_sm().text_color(muted).child(
                            "No open comments. Select text in the note, or a card on the whiteboard, to comment on it.",
                        ))
                    })
                    .when(resolved > 0, |this| {
                        let label =
                            if self.show_resolved { "Hide resolved".to_owned() } else { format!("Show {resolved} resolved") };
                        this.child(Button::new("show-resolved").ghost().xsmall().label(label).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.show_resolved = !this.show_resolved;
                                cx.notify();
                            },
                        )))
                    }),
            )
    }
}

impl PageView {
    /// Shows the page's comments; `me` is the signed-in user. Local notes
    /// and public links have none.
    pub fn follow_comments(&mut self, me: Id, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() || self.api.is_local() {
            return;
        }
        let (api, page) = (self.api.clone(), self.page.id.clone());
        let view = cx.new(|cx| CommentsView::new(api, page, me, window, cx));
        let events = cx.subscribe_in(&view, window, |this, _, event: &CommentsEvent, window, cx| match event {
            CommentsEvent::Changed => {
                this.show_threads(cx);
                this.find_awaited(window, cx);
            }
            CommentsEvent::Show(id) => this.show_thread(id, window, cx),
            CommentsEvent::OpenLink(url) => this.open_link(url, cx),
            CommentsEvent::Close => this.close_comments(cx),
            CommentsEvent::Failed(error) => cx.emit(PageEvent::Failed(error.clone())),
        });
        self.comments = Some((view, events));
    }

    pub(crate) fn comments(&self) -> Option<&Entity<CommentsView>> {
        self.comments.as_ref().map(|(view, _)| view)
    }

    /// Whether comments can be written here.
    pub(crate) fn can_comment(&self, cx: &App) -> bool {
        self.loaded() && self.comments().is_some_and(|view| view.read(cx).known())
    }

    /// The server says that comments changed.
    pub fn reload_comments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(view) = self.comments() {
            view.clone().update(cx, |view, cx| view.reload(window, cx));
        }
    }

    pub(crate) fn toggle_comments(&mut self, cx: &mut Context<Self>) {
        if self.comments_open {
            self.close_comments(cx);
        } else {
            self.comments_open = true;
            cx.notify();
        }
    }

    fn close_comments(&mut self, cx: &mut Context<Self>) {
        self.comments_open = false;
        if let Some(view) = self.comments() {
            view.clone().update(cx, |view, cx| view.pick(None, cx));
        }
        cx.notify();
    }

    /// Works out where the threads belong in the page as it is now, and
    /// tints the text and marks the cards they are about.
    pub(crate) fn show_threads(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.comments().cloned() else { return };
        let (_, cards) = self.board_cards();
        let mut places = HashMap::new();
        let mut marks = Vec::new();
        let mut on_cards: HashMap<Id, CardThreads> = HashMap::new();
        {
            let view = view.read(cx);
            let body = cards.first().map(|card| card.id.clone()).unwrap_or_default();
            let note = self.doc.places();
            let mut mark = |id: &Id, start: &str, end: &str, quote: &str, strong: bool, seen: bool| {
                let range = note.find_text(start, end, quote)?;
                let at = range.start;
                if seen {
                    marks.push(TextMark { id: id.clone(), range, strong });
                }
                Some(at)
            };
            for thread in view.threads() {
                let (open, picked) = (thread.resolved_at.is_none(), view.picked() == Some(&thread.id));
                let (place, card) = match &thread.anchor {
                    Anchor::Page => (Place::Page, Some(&body)),
                    Anchor::Text { start, end, quote } => {
                        let at = mark(&thread.id, start, end, quote, picked, open || picked);
                        (at.map_or(Place::Gone, Place::Text), Some(&body))
                    }
                    Anchor::Card { node } => match cards.iter().position(|card| card.id == *node) {
                        Some(ix) => (Place::Card(ix, self.card_title(&cards[ix])), Some(node)),
                        None => (Place::Gone, None),
                    },
                };
                if let Some(card) = card.filter(|_| open) {
                    on_cards
                        .entry(card.clone())
                        .and_modify(|known| known.count += 1)
                        .or_insert_with(|| CardThreads { count: 1, first: thread.id.clone() });
                }
                places.insert(thread.id.clone(), place);
            }
            if let Some(Anchor::Text { start, end, quote }) = view.drafted() {
                mark(&Id::new(), start, end, quote, true, true);
            }
        }
        // The page's own note, when it is being written on the whiteboard.
        let on_board = matches!(self.edited_card(), Some((_, true)));
        let again = marks.iter().map(|m| TextMark { id: m.id.clone(), range: m.range.clone(), strong: m.strong });
        let board_marks: Vec<TextMark> = if on_board { again.collect() } else { Vec::new() };
        let can_comment = self.can_comment(cx);
        self.note.update(cx, |note, cx| {
            note.set_marks(marks, cx);
            note.set_can_comment(can_comment, cx);
        });
        self.note_editor.update(cx, |note, cx| {
            note.set_marks(board_marks, cx);
            note.set_can_comment(can_comment, cx);
        });
        self.card_threads = on_cards;
        view.update(cx, |view, cx| view.set_places(places, cx));
        cx.notify();
    }

    /// A card in a few words.
    fn card_title(&self, card: &BoardNode) -> String {
        match card.page_id.as_ref() {
            Some(page) => self.titles.get(page).cloned().unwrap_or_else(|| "Deleted page".to_owned()),
            None => {
                let words = model::plain(&card.text);
                if words.is_empty() { "Empty note".to_owned() } else { words.chars().take(200).collect() }
            }
        }
    }

    /// Opens the panel to comment on the text selected in `editor`.
    pub(crate) fn comment_on_text(&mut self, editor: &Entity<RichEditor>, window: &mut Window, cx: &mut Context<Self>) {
        let card = if *editor == self.note_editor { self.edited_card() } else { None };
        let anchor = match card {
            // A card's text has no places that last: the comment is on the card.
            Some((node, false)) => Anchor::Card { node },
            _ => {
                let (anchor, head) = editor.read(cx).source_selection();
                let range = anchor.min(head)..anchor.max(head);
                let quote = self.doc.text().get(range.clone()).unwrap_or_default().trim_end().to_owned();
                match self.doc.anchor_text(range.start..range.start + quote.len()) {
                    Some((start, end)) => Anchor::Text { start, end, quote },
                    None => Anchor::Page,
                }
            }
        };
        self.comment_on(anchor, window, cx);
    }

    pub(crate) fn comment_on(&mut self, anchor: Anchor, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.comments().cloned() else { return };
        self.comments_open = true;
        view.update(cx, |view, cx| view.start(anchor, window, cx));
        cx.notify();
    }

    /// Text or a card with comments was clicked: looks at the thread. The
    /// panel opens where there is room for it beside the page; on a phone it
    /// would be in the way of someone who only means to write there.
    pub(crate) fn pick_thread(&mut self, id: &str, window: &Window, cx: &mut Context<Self>) {
        let Some(view) = self.comments().cloned().filter(|_| !id.is_empty()) else { return };
        self.comments_open |= !ui::is_compact(window);
        if self.comments_open {
            view.update(cx, |view, cx| view.pick(Some(id.to_owned()), cx));
            cx.notify();
        }
    }

    /// Opens the panel on a thread, from a card's count of them.
    pub(crate) fn open_thread(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(view) = self.comments().cloned() else { return };
        self.comments_open = true;
        view.update(cx, |view, cx| view.pick(Some(id.to_owned()), cx));
        cx.notify();
    }

    /// Goes to a place on the page, as soon as the page and its comments
    /// are here.
    pub fn go_to_spot(&mut self, spot: Spot, window: &mut Window, cx: &mut Context<Self>) {
        self.awaited = Some(spot);
        self.find_awaited(window, cx);
    }

    pub(crate) fn find_awaited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.loaded() {
            return;
        }
        match self.awaited.clone() {
            None => {}
            Some(Spot::Thread(id)) => {
                if self.comments().is_some_and(|view| view.read(cx).threads().iter().any(|thread| thread.id == id)) {
                    self.awaited = None;
                    self.open_thread(&id, cx);
                    self.show_thread(&id, window, cx);
                }
            }
            Some(Spot::Mention(user)) => {
                self.awaited = None;
                let names = |text: &str| mentions(text).into_iter().find(|(id, _)| *id == user).map(|(_, range)| range.start);
                if let Some(at) = names(&self.doc.text()) {
                    self.show_text(at, window, cx);
                } else if let Some(card) = self.board_cards().1.iter().find(|card| names(&card.text).is_some()) {
                    self.show_on_board(card.id.clone(), window, cx);
                }
            }
            Some(Spot::Task(task)) => {
                self.awaited = None;
                match task.node_id {
                    Some(node) => self.show_on_board(node, window, cx),
                    None => {
                        let line = find(&self.doc.text(), task.line, &task.text).map_or(task.line, |task| task.line);
                        self.show_line(line, window, cx);
                    }
                }
            }
            Some(Spot::TaskOf(user)) => {
                self.awaited = None;
                if let Some(task) = last_for(&self.doc.text(), &user) {
                    self.show_line(task.line, window, cx);
                } else if let Some(card) = self.board_cards().1.iter().find(|card| last_for(&card.text, &user).is_some()) {
                    self.show_on_board(card.id.clone(), window, cx);
                }
            }
            Some(Spot::Words(query)) => {
                self.awaited = None;
                let in_note = query.place(&self.doc.text());
                let cards = self.board_cards().1;
                let on_cards = cards.iter().filter_map(|card| Some((query.place(&card.text)?.0, &card.id)));
                // The first of the best, the note before the cards.
                let card = on_cards.rev().max_by_key(|(count, _)| *count);
                match (in_note, card) {
                    (Some((count, at)), card) if card.is_none_or(|(on_card, _)| on_card <= count) => {
                        self.note.update(cx, |note, cx| note.mark_words(query, cx));
                        self.show_text(at, window, cx);
                    }
                    (_, Some((_, card))) => self.show_on_board(card.clone(), window, cx),
                    _ => {}
                }
            }
        }
    }

    /// Brings a line of the note's markdown into view and marks it.
    fn show_line(&mut self, line: u32, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.doc.text();
        let at = text.split_inclusive('\n').take(line as usize).map(str::len).sum();
        self.note.update(cx, |note, cx| note.mark_block(at, cx));
        self.show_text(at, window, cx);
    }

    /// Brings a place in the note, given in its markdown, into view.
    fn show_text(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.set_mode(Mode::Page, window, cx);
        // Once the note has been drawn, also if it was not shown before.
        cx.on_next_frame(window, move |_, window, cx| {
            cx.on_next_frame(window, move |this, _, cx| {
                this.bring_text_into_view(at, cx);
            });
        });
    }

    fn show_on_board(&mut self, node: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.set_mode(Mode::Board, window, cx);
        // Once the board has been laid out, also if it was not shown before.
        cx.on_next_frame(window, move |_, window, cx| {
            cx.on_next_frame(window, move |this, _, cx| this.show_card(&node, cx));
        });
    }

    /// Brings what a thread is about into view.
    fn show_thread(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.comments() else { return };
        let view = view.read(cx);
        let Some(thread) = view.threads().iter().find(|thread| thread.id == id) else { return };
        match (&thread.anchor, view.place(thread).clone()) {
            (Anchor::Card { node }, Place::Card(..)) => {
                let node = node.clone();
                self.show_on_board(node, window, cx);
            }
            (Anchor::Text { .. }, Place::Text(at)) if self.mode() != Mode::Board => {
                self.show_text(at, window, cx);
            }
            (Anchor::Text { .. }, Place::Text(_)) => {
                if let Some(body) = self.board_cards().1.first().map(|card| card.id.clone()) {
                    self.show_card(&body, cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    /// The panel, beside the page or, on a narrow window, over its lower part.
    pub(crate) fn render_comments(&self, window: &Window, cx: &App) -> Option<Div> {
        let view = self.comments().filter(|_| self.comments_open)?.clone();
        let panel = div().flex_shrink_0().bg(cx.theme().background).border_color(cx.theme().border).child(view);
        if !ui::is_compact(window) {
            return Some(panel.w(px(320.)).h_full().border_l_1());
        }
        // Above a phone's keyboard, which covers part of the window.
        let visible = window.fully_visible_bounds().bottom();
        let hidden = (window.viewport_size().height - visible).max(px(0.));
        Some(panel.w_full().h(visible * 0.55 + hidden).pb(hidden).border_t_1())
    }
}

/// The open threads about a card.
pub struct CardThreads {
    pub count: usize,
    first: Id,
}

impl CardThreads {
    /// The one to look at first.
    pub fn first(&self) -> &Id {
        &self.first
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports its own `test` attribute, which would shadow the standard one.
    use super::Place;

    #[test]
    fn threads_follow_the_order_of_the_page() {
        let mut places =
            vec![Place::Gone, Place::Card(1, "b".into()), Place::Text(90), Place::Card(0, "z".into()), Place::Text(8), Place::Page];
        places.sort_by(Place::order);
        assert_eq!(
            places,
            [Place::Page, Place::Text(8), Place::Text(90), Place::Card(0, "z".into()), Place::Card(1, "b".into()), Place::Gone]
        );
    }
}
