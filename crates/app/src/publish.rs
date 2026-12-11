//! Publishing a whole organization as documentation.
//!
//! One read-only link shows every page of the organization, new ones
//! included, to anyone who has it. Its owners and administrators switch it
//! on and off; members see whether it is on and can copy the link.
//! Switching it off kills the link for good; switching on again makes a new
//! one.

use clown_core::{Org, OrgPublication};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{self, Api, NetResult};
use crate::ui;

struct PublishView {
    api: Api,
    org: Org,
    state: Option<OrgPublication>,
    error: Option<SharedString>,
    busy: bool,
}

impl PublishView {
    fn new(api: Api, org: Org, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self { api, org, state: None, error: None, busy: false };
        let path = this.path();
        this.request(window, cx, async move |api| api.get(&path).await);
        this
    }

    fn path(&self) -> String {
        format!("/api/orgs/{}/publish", self.org.id)
    }

    /// Runs one request at a time and shows the state it answers with.
    fn request(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        call: impl AsyncFnOnce(Api) -> NetResult<OrgPublication> + 'static,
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
                    Ok(state) => {
                        this.state = Some(state);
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

/// Why search engines will not list it, which people publishing docs expect.
const NOT_INDEXED: &str = "Search engines do not list it: the app draws the pages itself instead of serving them as \
     web pages, so only people with the link find it.";

impl Render for PublishView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let Some(state) = self.state.clone() else {
            let text = self.error.clone().unwrap_or_else(|| "Loading…".into());
            return v_flex().child(div().text_sm().text_color(muted).child(text));
        };
        let path = self.path();
        let pages = match state.page_count {
            1 => "its 1 page".to_owned(),
            n => format!("all {n} of its pages"),
        };
        let mut body = v_flex().gap_3();
        match &state.token {
            Some(token) => {
                let link = self.link(token);
                let (to_copy, to_open, to_share) = (link.clone(), link.clone(), link.clone());
                body = body
                    .child(div().text_sm().child(format!(
                        "“{}” is published. Anyone with this link can read {pages}, with a list of them all, \
                         without signing in. Pages added later appear in it; pages in the trash do not.",
                        self.org.name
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
                            .child(
                                Button::new("publish-copy").primary().small().icon(IconName::Copy).label("Copy link").on_click(
                                    move |_, window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(to_copy.clone()));
                                        window.push_notification((NotificationType::Success, "Link copied."), cx);
                                    },
                                ),
                            )
                            // A phone has a share sheet: straight to a chat or mail.
                            .when(cfg!(target_os = "android"), |row| {
                                row.child(
                                    Button::new("publish-send")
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
                                Button::new("publish-open")
                                    .outline()
                                    .small()
                                    .icon(IconName::ExternalLink)
                                    .label("Open")
                                    .on_click(move |_, _, cx| cx.open_url(&to_open)),
                            )
                            .child(div().flex_1())
                            .when(state.can_change, |this| {
                                this.child(
                                    Button::new("publish-stop")
                                        .danger()
                                        .small()
                                        .label("Stop publishing")
                                        .disabled(self.busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let path = path.clone();
                                            this.request(window, cx, async move |api| {
                                                api.delete(&path).await?;
                                                api.get(&path).await
                                            });
                                        })),
                                )
                            }),
                    )
                    .when(state.can_change, |this| {
                        this.child(div().text_xs().text_color(muted).child(
                            "Stopping makes this link stop working for good. Publishing again gives a new link.",
                        ))
                    });
            }
            None => {
                body = body.child(div().text_sm().child(format!(
                    "Publish “{}” to let people without an account read {pages}, with a list of them all. \
                     They cannot change anything. Pages added later appear in it.",
                    self.org.name
                )));
                body = if state.can_change {
                    body.child(
                        h_flex().child(
                            Button::new("publish-create")
                                .primary()
                                .small()
                                .icon(IconName::Globe)
                                .label("Publish")
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let path = path.clone();
                                    this.request(window, cx, async move |api| api.post(&path, &()).await);
                                })),
                        ),
                    )
                } else {
                    body.child(
                        div()
                            .p_2()
                            .rounded_md()
                            .bg(cx.theme().muted)
                            .text_sm()
                            .child("It is not published. Its owners and administrators can publish it."),
                    )
                };
            }
        }
        body.child(div().text_xs().text_color(muted).child(NOT_INDEXED))
            .when_some(self.error.clone(), |body, error| {
                body.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
    }
}

pub fn open_publish_dialog(api: Api, org: Org, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| PublishView::new(api, org, window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        dialog.title("Publish as documentation").width(ui::dialog_width(520., window)).child(view.clone())
    });
}
