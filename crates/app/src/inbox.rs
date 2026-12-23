//! The inbox: who named the user, answered them or commented on their pages.

use clown_core::inbox::{Inbox, Notice, NoticeKind, ReadNotices};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{Api, NetError};
use crate::rich::model;
use crate::ui;

/// How much of a comment or a line is shown, in characters.
const EXCERPT: usize = 240;

pub enum InboxEvent {
    /// A notice was clicked: go to what it is about.
    Open(Notice),
    Failed(NetError),
}

pub struct InboxView {
    api: Api,
    /// None until the server has answered; an older one has no inbox.
    inbox: Option<Inbox>,
}

impl EventEmitter<InboxEvent> for InboxView {}

impl InboxView {
    pub fn new(api: Api, cx: &mut Context<Self>) -> Self {
        let mut this = Self { api, inbox: None };
        this.reload(cx);
        this
    }

    /// How many notices are unread, when there is an inbox.
    pub fn unread(&self) -> Option<usize> {
        self.inbox.as_ref().map(|inbox| inbox.unread)
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn(async move |this, cx| {
            let outcome = api.get::<Inbox>("/api/inbox").await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(inbox) => {
                    this.inbox = Some(inbox);
                    cx.notify();
                }
                Err(error) => log::warn!("inbox: {error}"),
            });
        })
        .detach();
    }

    fn mark_read(&mut self, what: ReadNotices, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn(async move |this, cx| {
            let outcome = api.post::<()>("/api/inbox/read", &what).await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(()) => this.reload(cx),
                Err(error) => cx.emit(InboxEvent::Failed(error)),
            });
        })
        .detach();
    }

    fn open(&mut self, notice: &Notice, cx: &mut Context<Self>) {
        if !notice.read {
            self.mark_read(ReadNotices { ids: vec![notice.id.clone()], all: false }, cx);
        }
        cx.emit(InboxEvent::Open(notice.clone()));
    }

    fn render_notice(&self, ix: usize, notice: &Notice, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let what = match (notice.kind, &notice.thread_id) {
            (NoticeKind::Mention, None) => "mentioned you on",
            (NoticeKind::Mention, Some(_)) => "mentioned you in a comment on",
            (NoticeKind::Task, _) => "gave you a task on",
            (NoticeKind::Reply, _) => "replied on",
            (NoticeKind::Comment, _) => "commented on",
        };
        let title = if notice.page_title.is_empty() { "Untitled" } else { notice.page_title.as_str() };
        let headline = format!("{} {what} {title}", notice.actor.name);
        let bold = HighlightStyle { font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() };
        let page_from = headline.len() - title.len();
        let headline_len = headline.len();
        let words = model::plain(&notice.text);
        let mut excerpt: String = words.chars().take(EXCERPT).collect();
        if excerpt.len() < words.len() {
            excerpt.push('…');
        }
        let clicked = notice.clone();
        h_flex()
            .id(("notice", ix))
            .items_start()
            .gap_3()
            .p_2()
            .rounded_md()
            .cursor_pointer()
            .hover(|style| style.bg(theme.accent))
            .on_click(cx.listener(move |this, _, _, cx| this.open(&clicked, cx)))
            .child(ui::avatar(&notice.actor, px(28.), cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().child(StyledText::new(headline).with_highlights([
                        (0..notice.actor.name.len(), bold),
                        (page_from..headline_len, bold),
                    ])))
                    .when(!excerpt.is_empty(), |this| this.child(div().text_sm().text_color(muted).line_clamp(2).child(excerpt)))
                    .child(div().text_xs().text_color(muted).child(ui::format_moment(notice.created_at))),
            )
            .child(
                div()
                    .size(px(8.))
                    .mt(px(6.))
                    .flex_shrink_0()
                    .rounded_full()
                    .when(!notice.read, |this| this.bg(theme.primary)),
            )
    }
}

impl Render for InboxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let notices = self.inbox.as_ref().map(|inbox| inbox.notices.clone()).unwrap_or_default();
        let unread = self.unread().unwrap_or_default();
        let height = (f32::from(window.viewport_size().height) - 220.).clamp(200., 560.);
        v_flex()
            .w_full()
            .gap_2()
            .when(unread > 0, |this| {
                this.child(
                    h_flex().justify_between().child(div().text_sm().text_color(muted).child(format!("{unread} unread"))).child(
                        Button::new("read-all").ghost().small().label("Mark all as read").on_click(
                            cx.listener(|this, _, _, cx| this.mark_read(ReadNotices { all: true, ..Default::default() }, cx)),
                        ),
                    ),
                )
            })
            .when(notices.is_empty(), |this| {
                this.child(div().py_4().text_sm().text_color(muted).child(
                    "Nothing yet. You will find it here when someone mentions you with @, gives you a task, answers you or \
                     comments on a page you made.",
                ))
            })
            .child(
                v_flex()
                    .id("inbox-list")
                    .max_h(px(height))
                    .overflow_y_scrollbar()
                    .children(notices.iter().enumerate().map(|(ix, notice)| self.render_notice(ix, notice, cx))),
            )
    }
}

/// How many are unread, short enough for the bell.
pub fn count_label(unread: usize) -> Option<SharedString> {
    match unread {
        0 => None,
        1..=99 => Some(unread.to_string().into()),
        _ => Some("99+".into()),
    }
}
