//! Sharing a page by public link.
//!
//! A link shows its page and every page below it, read-only, to anyone who
//! has it. There is one link per page; switching it off kills it for good.

use clown_core::{PageMeta, ShareInfo};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{self, Api, NetResult};
use crate::ui;

struct ShareView {
    api: Api,
    page: PageMeta,
    info: Option<ShareInfo>,
    error: Option<SharedString>,
    busy: bool,
}

impl ShareView {
    fn new(api: Api, page: PageMeta, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self { api, page, info: None, error: None, busy: false };
        let path = this.path();
        this.request(window, cx, async move |api| api.get(&path).await);
        this
    }

    fn path(&self) -> String {
        format!("/api/pages/{}/share", self.page.id)
    }

    /// Runs one request at a time and shows the state it answers with.
    fn request(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        call: impl AsyncFnOnce(Api) -> NetResult<ShareInfo> + 'static,
    ) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = call(api).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match outcome {
                    Ok(info) => {
                        this.info = Some(info);
                        this.error = None;
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn link(&self, token: &str) -> String {
        net::share_link(net::launch().client.as_deref(), self.api.base(), token)
    }
}

/// "this page" or "this page and its 3 sub-pages".
fn scope(page_count: usize) -> String {
    match page_count.saturating_sub(1) {
        0 => "this page".to_owned(),
        1 => "this page and its sub-page".to_owned(),
        n => format!("this page and its {n} sub-pages"),
    }
}

impl Render for ShareView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let Some(info) = self.info.clone() else {
            let text = self.error.clone().unwrap_or_else(|| "Loading…".into());
            return v_flex().child(div().text_sm().text_color(muted).child(text));
        };
        let path = self.path();
        let mut body = v_flex().gap_3();

        match &info.token {
            Some(token) => {
                let link = self.link(token);
                let (to_copy, to_open, to_share) = (link.clone(), link.clone(), link.clone());
                body = body
                    .child(div().text_sm().child(format!(
                        "Anyone with this link can read {}, without signing in. They cannot change anything. \
                         Pages added below it later are included.",
                        scope(info.page_count)
                    )))
                    .child(
                        div()
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().muted)
                            .text_sm()
                            .font_family(cx.theme().mono_font_family.clone())
                            .child(link),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(Button::new("share-copy").primary().small().icon(IconName::Copy).label("Copy link").on_click(
                                move |_, window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(to_copy.clone()));
                                    window.push_notification((NotificationType::Success, "Link copied."), cx);
                                },
                            ))
                            // A phone has a share sheet: straight to a chat or mail.
                            .when(cfg!(target_os = "android"), |row| {
                                row.child(
                                    Button::new("share-send")
                                        .outline()
                                        .small()
                                        .icon(gpui_kit::assets::IconName::Share2)
                                        .label("Share…")
                                        .on_click(move |_, _, _| {
                                            #[cfg(target_os = "android")]
                                            crate::phone::share_text(&to_share);
                                            let _ = &to_share;
                                        }),
                                )
                            })
                            .child(
                                Button::new("share-open")
                                    .outline()
                                    .small()
                                    .icon(IconName::ExternalLink)
                                    .label("Open")
                                    .on_click(move |_, _, cx| cx.open_url(&to_open)),
                            )
                            .child(div().flex_1())
                            .child(
                                Button::new("share-stop")
                                    .danger()
                                    .small()
                                    .label("Stop sharing")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let path = path.clone();
                                        this.request(window, cx, async move |api| {
                                            api.delete(&path).await?;
                                            api.get(&path).await
                                        });
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Stopping makes this link stop working for good. Sharing again gives a new link."),
                    );
            }
            None => {
                body = body
                    .child(div().text_sm().child(format!(
                        "Create a public link to let people without an account read {}. They cannot change anything.",
                        scope(info.page_count)
                    )))
                    .child(
                        h_flex().child(
                            Button::new("share-create")
                                .primary()
                                .small()
                                .icon(IconName::Globe)
                                .label("Create public link")
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let path = path.clone();
                                    this.request(window, cx, async move |api| api.post(&path, &()).await);
                                })),
                        ),
                    );
            }
        }
        body.when_some(info.inherited_from, |body, above| {
            body.child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(cx.theme().muted)
                    .text_sm()
                    .child(format!("This page is already public through the link on “{}”, a page above it.", above.title)),
            )
        })
        .when_some(self.error.clone(), |body, error| {
            body.child(div().text_sm().text_color(cx.theme().danger).child(error))
        })
    }
}

pub fn open_share_dialog(api: Api, page: PageMeta, window: &mut Window, cx: &mut App) {
    let title = format!("Share “{}”", page.title);
    let view = cx.new(|cx| ShareView::new(api, page, window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        dialog.title(title.clone()).width(ui::dialog_width(520., window)).child(view.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::scope;

    #[test]
    fn the_scope_counts_sub_pages() {
        assert_eq!(scope(1), "this page");
        assert_eq!(scope(2), "this page and its sub-page");
        assert_eq!(scope(5), "this page and its 4 sub-pages");
    }
}
