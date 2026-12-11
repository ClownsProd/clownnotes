//! The trash of an organization: deleted pages, which can be restored until
//! they are deleted for good, by hand or after [`TRASH_KEEP_DAYS`].

use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{Api, NetResult};
use crate::ui::format_moment;

struct TrashView {
    api: Api,
    org: Org,
    /// `None` until the list has arrived.
    trash: Option<Trash>,
    error: Option<SharedString>,
}

/// When a page in the trash goes for good, for people.
fn goes_for_good(deleted_at: i64, keep_days: i64) -> String {
    const DAY: i64 = 86_400_000;
    let left = deleted_at + keep_days * DAY - crate::net::now_ms();
    if left <= 0 {
        // The cleanup runs every hour.
        return "removed for good within the hour".to_owned();
    }
    match (left + DAY - 1) / DAY {
        1 => "removed for good within a day".to_owned(),
        days => format!("removed for good in {days} days"),
    }
}

impl TrashView {
    fn new(api: Api, org: Org, cx: &mut Context<Self>) -> Self {
        let mut this = Self { api, org, trash: None, error: None };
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
            let outcome = api.get::<Trash>(&path).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(trash) = this.finish(outcome, cx) {
                    this.trash = Some(trash);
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

    /// Deletes one page for good, or with `None` everything in the trash.
    fn delete_for_good(&mut self, id: Option<Id>, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let org = self.org.id.clone();
        cx.spawn(async move |this, cx| {
            let outcome = match id {
                Some(id) => api.post::<()>(&format!("/api/pages/{id}/purge"), &()).await,
                None => api.delete(&format!("/api/orgs/{org}/trash")).await,
            };
            let _ = this.update(cx, |this, cx| {
                this.finish(outcome, cx);
                this.reload(cx);
            });
        })
        .detach();
    }

    fn confirm_delete(&mut self, page: Option<&TrashedPage>, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let id = page.map(|page| page.id.clone());
        let (title, description) = match page {
            Some(page) => (
                format!("Delete “{}” forever?", page.title),
                "The page, the sub-pages deleted with it and their history are removed. This cannot be undone."
                    .to_owned(),
            ),
            None => (
                format!("Empty the trash of {}?", self.org.name),
                "Every page in the trash and its history are removed. This cannot be undone.".to_owned(),
            ),
        };
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, id) = (view.clone(), id.clone());
            alert
                .confirm()
                .title(title.clone())
                .description(description.clone())
                .ok_text("Delete forever")
                .on_ok(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| this.delete_for_good(id.clone(), cx));
                    true
                })
        });
    }
}

impl Render for TrashView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex().id("trash-list").gap_2().max_h(px(360.)).overflow_y_scrollbar();
        let (keep_days, can_delete, any) = match &self.trash {
            Some(trash) => (trash.keep_days, trash.can_delete, !trash.pages.is_empty()),
            None => (TRASH_KEEP_DAYS, false, false),
        };
        match &self.trash {
            None => list = list.child(div().text_sm().text_color(muted).child("Loading…")),
            Some(trash) if trash.pages.is_empty() => {
                list = list.child(div().text_sm().text_color(muted).child("The trash is empty."));
            }
            Some(trash) => {
                for (ix, page) in trash.pages.iter().enumerate() {
                    let (id, doomed) = (page.id.clone(), page.clone());
                    let when = format!(
                        "Deleted {} · {}",
                        format_moment(page.deleted_at),
                        goes_for_good(page.deleted_at, trash.keep_days)
                    );
                    list = list.child(
                        h_flex()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().truncate().child(page.title.clone()))
                                    .child(div().text_xs().text_color(muted).child(when)),
                            )
                            .child(
                                Button::new(("restore", ix))
                                    .outline()
                                    .small()
                                    .label("Restore")
                                    .on_click(cx.listener(move |this, _, _, cx| this.restore(id.clone(), cx))),
                            )
                            .when(trash.can_delete, |row| {
                                row.child(
                                    Button::new(("delete-for-good", ix))
                                        .ghost()
                                        .small()
                                        .label("Delete forever")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_delete(Some(&doomed), window, cx)
                                        })),
                                )
                            }),
                    );
                }
            }
        }
        let mut about = format!(
            "Pages stay here for {keep_days} days, then they are deleted for good. Restoring a page also \
             restores the sub-pages deleted with it; if its parent page is gone, it returns at the top level."
        );
        if self.trash.is_some() && !can_delete {
            about.push_str(" Only the organization's owners can delete pages for good sooner.");
        }
        v_flex()
            .gap_3()
            .child(div().text_sm().text_color(muted).child(about))
            .child(list)
            .when(can_delete && any, |this| {
                this.child(
                    h_flex().justify_end().child(
                        Button::new("empty-trash")
                            .danger()
                            .small()
                            .label("Empty trash")
                            .on_click(cx.listener(|this, _, window, cx| this.confirm_delete(None, window, cx))),
                    ),
                )
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
    }
}

pub fn open_trash_dialog(api: Api, org: Org, window: &mut Window, cx: &mut App) {
    let title = format!("Trash of {}", org.name);
    let view = cx.new(|cx| TrashView::new(api, org, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        dialog.title(title.clone()).width(crate::ui::dialog_width(560., window)).child(view.clone())
    });
}
