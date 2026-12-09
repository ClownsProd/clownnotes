//! The trash of an organization: deleted pages, which can be restored.

use clown_core::*;
use gpui_kit::component::button::Button;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{Api, NetResult};
use crate::ui::format_date;

struct TrashView {
    api: Api,
    org: Org,
    /// `None` until the list has arrived.
    pages: Option<Vec<TrashedPage>>,
    error: Option<SharedString>,
}

impl TrashView {
    fn new(api: Api, org: Org, cx: &mut Context<Self>) -> Self {
        let mut this = Self { api, org, pages: None, error: None };
        this.reload(cx);
        this
    }

    fn finish<T>(&mut self, outcome: NetResult<T>, cx: &mut Context<Self>) -> Option<T> {
        self.error = outcome.as_ref().err().map(|error| error.to_string().into());
        cx.notify();
        outcome.ok()
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let path = format!("/api/orgs/{}/trash", self.org.id);
        cx.spawn(async move |this, cx| {
            let outcome = api.get::<Vec<TrashedPage>>(&path).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(pages) = this.finish(outcome, cx) {
                    this.pages = Some(pages);
                }
            });
        })
        .detach();
    }

    fn restore(&mut self, id: Id, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn(async move |this, cx| {
            // The page tree updates on its own: the server announces the change.
            let outcome = api.post::<PageMeta>(&format!("/api/pages/{id}/restore"), &()).await;
            let _ = this.update(cx, |this, cx| {
                if this.finish(outcome, cx).is_some() {
                    // Pages deleted together with it come back together with it.
                    this.reload(cx);
                }
            });
        })
        .detach();
    }
}

impl Render for TrashView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex().id("trash-list").gap_1().max_h(px(360.)).overflow_y_scrollbar();
        match &self.pages {
            None => list = list.child(div().text_sm().text_color(muted).child("Loading…")),
            Some(pages) if pages.is_empty() => {
                list = list.child(div().text_sm().text_color(muted).child("The trash is empty."));
            }
            Some(pages) => {
                for (ix, page) in pages.iter().enumerate() {
                    let id = page.id.clone();
                    list = list.child(
                        h_flex()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().truncate().child(page.title.clone()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(format!("deleted {}", format_date(page.deleted_at))),
                                    ),
                            )
                            .child(
                                Button::new(("restore", ix))
                                    .outline()
                                    .small()
                                    .label("Restore")
                                    .on_click(cx.listener(move |this, _, _, cx| this.restore(id.clone(), cx))),
                            ),
                    );
                }
            }
        }
        v_flex()
            .gap_3()
            .child(div().text_sm().text_color(muted).child(
                "Restoring a page also restores the sub-pages deleted with it. \
                 If its parent page is gone, it returns at the top level.",
            ))
            .child(list)
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
    }
}

pub fn open_trash_dialog(api: Api, org: Org, window: &mut Window, cx: &mut App) {
    let title = format!("Trash of {}", org.name);
    let view = cx.new(|cx| TrashView::new(api, org, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        dialog.title(title.clone()).width(crate::ui::dialog_width(520., window)).child(view.clone())
    });
}
