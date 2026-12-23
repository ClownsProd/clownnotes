//! A page's history: the versions the server saved of it, each shown as it
//! was, and rolling the page back to one of them.

use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{Api, NetError};
use crate::ui;

pub enum HistoryEvent {
    /// The page was rolled back; the dialog can close.
    Restored,
    Failed(NetError),
}

pub struct HistoryView {
    api: Api,
    page_id: Id,
    /// `None` until the list has arrived.
    versions: Option<Vec<PageVersion>>,
    selected: Option<Id>,
    detail: Option<PageVersionDetail>,
    restoring: bool,
    /// Asking to confirm the rollback.
    confirming: bool,
}

impl EventEmitter<HistoryEvent> for HistoryView {}

impl HistoryView {
    pub fn new(api: Api, page_id: Id, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let this = Self {
            api,
            page_id,
            versions: None,
            selected: None,
            detail: None,
            restoring: false,
            confirming: false,
        };
        let (api, id) = (this.api.clone(), this.page_id.clone());
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.get::<Vec<PageVersion>>(&format!("/api/pages/{id}/versions")).await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(versions) => {
                    let first = versions.first().map(|v| v.id.clone());
                    this.versions = Some(versions);
                    if let Some(first) = first {
                        this.select(first, window, cx);
                    }
                    cx.notify();
                }
                Err(error) => cx.emit(HistoryEvent::Failed(error)),
            });
        })
        .detach();
        this
    }

    fn select(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&id) {
            return;
        }
        self.selected = Some(id.clone());
        self.confirming = false;
        self.detail = None;
        let (api, page) = (self.api.clone(), self.page_id.clone());
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.get::<PageVersionDetail>(&format!("/api/pages/{page}/versions/{id}")).await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(detail) if this.selected.as_ref() == Some(&detail.version.id) => {
                    this.detail = Some(detail);
                    cx.notify();
                }
                Ok(_) => {}
                Err(error) => cx.emit(HistoryEvent::Failed(error)),
            });
        })
        .detach();
        cx.notify();
    }

    fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else { return };
        if std::mem::replace(&mut self.restoring, true) {
            return;
        }
        let (api, page) = (self.api.clone(), self.page_id.clone());
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.post::<PageMeta>(&format!("/api/pages/{page}/versions/{id}/restore"), &()).await;
            let _ = this.update(cx, |this, cx| {
                this.restoring = false;
                match outcome {
                    Ok(_) => cx.emit(HistoryEvent::Restored),
                    Err(error) => cx.emit(HistoryEvent::Failed(error)),
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn render_list(&self, versions: &[PageVersion], compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = v_flex()
            .id("history-list")
            .when(!compact, |this| this.w(px(240.)).flex_shrink_0().h_full().border_r_1().border_color(cx.theme().border))
            .when(compact, |this| this.w_full().max_h(px(180.)).border_b_1().border_color(cx.theme().border))
            .pr_2()
            .pb_2()
            .gap_1()
            .overflow_y_scrollbar();
        for (ix, version) in versions.iter().enumerate() {
            let selected = self.selected.as_ref() == Some(&version.id);
            let id = version.id.clone();
            let who = version.editors.join(", ");
            let mut detail = format!("{} characters", version.chars);
            if version.board_items > 0 {
                detail.push_str(&format!(" · {} on the whiteboard", version.board_items));
            }
            list = list.child(
                v_flex()
                    .id(("version", ix))
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |this| this.bg(cx.theme().accent))
                    .hover(|style| style.bg(cx.theme().accent))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().text_sm().font_medium().child(ui::format_moment(version.created_at)))
                            .when(version.reason == "restore", |this| {
                                this.child(
                                    div()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(cx.theme().muted)
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("before a rollback"),
                                )
                            }),
                    )
                    .when(!who.is_empty(), |this| {
                        this.child(div().text_xs().text_color(cx.theme().muted_foreground).truncate().child(who))
                    })
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(detail))
                    .on_click(cx.listener(move |this, _, window, cx| this.select(id.clone(), window, cx))),
            );
        }
        list
    }

    fn render_preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let Some(detail) = &self.detail else {
            return div().p_4().text_sm().text_color(muted).child("Loading…").into_any_element();
        };
        let board = &detail.board;
        let note = if detail.markdown.trim().is_empty() {
            div().text_sm().text_color(muted).child("The note was empty.").into_any_element()
        } else {
            crate::rich::render_static(
                &detail.markdown,
                &crate::rich::Around { page: Some(self.page_id.clone()), ..Default::default() },
                cx,
            )
        };
        let restore = if self.confirming {
            h_flex()
                .gap_2()
                .child(div().text_sm().child("Roll the page back to this version?"))
                .child(
                    Button::new("restore-cancel")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming = false;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("restore-confirm")
                        .primary()
                        .small()
                        .label(if self.restoring { "Rolling back…" } else { "Roll back" })
                        .disabled(self.restoring)
                        .on_click(cx.listener(|this, _, window, cx| this.restore(window, cx))),
                )
                .into_any_element()
        } else {
            Button::new("restore")
                .primary()
                .small()
                .icon(gpui_kit::assets::IconName::RotateCcw)
                .label("Restore this version")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.confirming = true;
                    cx.notify();
                }))
                .into_any_element()
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("The page is saved as it is now before rolling back, so this can be undone here."),
                    )
                    .child(restore),
            )
            .child(
                div()
                    .id("history-preview")
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .overflow_y_scrollbar()
                    .child(note)
                    .when(!board.nodes.is_empty() || !board.strokes.is_empty(), |this| {
                        this.child(div().pt_4().text_xs().text_color(muted).child(format!(
                            "Whiteboard: {} cards, {} connectors, {} drawings",
                            board.nodes.len(),
                            board.edges.len(),
                            board.strokes.len()
                        )))
                    }),
            )
            .into_any_element()
    }
}

impl Render for HistoryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        let height = (f32::from(window.viewport_size().height) - 200.).clamp(240., 640.);
        let body = match self.versions.clone() {
            None => div().text_sm().text_color(cx.theme().muted_foreground).child("Loading…").into_any_element(),
            Some(versions) if versions.is_empty() => div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(
                    "No earlier versions yet. A version is kept whenever the page is edited again after ten \
                     minutes, and before every rollback.",
                )
                .into_any_element(),
            Some(versions) => {
                let list = self.render_list(&versions, compact, cx).into_any_element();
                let preview = self.render_preview(cx);
                if compact {
                    v_flex().size_full().gap_3().child(list).child(preview).into_any_element()
                } else {
                    h_flex().size_full().gap_4().items_start().child(list).child(preview).into_any_element()
                }
            }
        };
        div().w_full().h(px(height)).child(body)
    }
}
