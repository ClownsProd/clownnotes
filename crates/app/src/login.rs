//! The sign-in screen.

use clown_core::{LoginRequest, LoginResponse, MeResponse};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, StyledExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{self, Api};

/// Emitted once the server has accepted the credentials.
pub struct SignedIn {
    pub api: Api,
    pub me: MeResponse,
}

pub struct LoginView {
    /// Set when the client was served by its server: there is nothing to choose.
    fixed_server: Option<String>,
    server: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    busy: bool,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SignedIn> for LoginView {}

impl LoginView {
    pub fn new(
        notice: Option<String>,
        server: String,
        server_is_fixed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let fixed_server = server_is_fixed.then(|| server.clone());
        let server = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Server address, e.g. https://notes.example.com").default_value(server)
        });
        let username = cx.new(|cx| InputState::new(window, cx).placeholder("Username"));
        let password = cx.new(|cx| InputState::new(window, cx).placeholder("Password").masked(true));
        let submit_on_enter = |this: &mut Self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit(window, cx);
            }
        };
        let _subscriptions = vec![
            cx.subscribe_in(&server, window, submit_on_enter),
            cx.subscribe_in(&username, window, submit_on_enter),
            cx.subscribe_in(&password, window, submit_on_enter),
        ];
        // Start in the first field that still needs filling in.
        let first = if fixed_server.is_none() && server.read(cx).value().is_empty() { &server } else { &username };
        first.update(cx, |state, cx| state.focus(window, cx));
        Self { fixed_server, server, username, password, busy: false, error: notice, _subscriptions }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let server = match &self.fixed_server {
            Some(server) => server.clone(),
            None => with_scheme(self.server.read(cx).value().trim()),
        };
        let username = self.username.read(cx).value().trim().to_owned();
        let password = self.password.read(cx).value().to_string();
        if server.is_empty() || username.is_empty() || password.is_empty() {
            self.error = Some(
                if self.fixed_server.is_some() {
                    "Enter your username and your password."
                } else {
                    "Enter the server address, your username and your password."
                }
                .into(),
            );
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let api = Api::new(&server, None, cx.background_executor().clone());
        cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let login: LoginResponse = api.post("/api/auth/login", &LoginRequest { username, password }).await?;
                let api = api.with_token(Some(login.token));
                let me: MeResponse = api.get("/api/me").await?;
                Ok::<_, net::NetError>((api, me))
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match outcome {
                    Ok((api, me)) => cx.emit(SignedIn { api, me }),
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for LoginView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().size_full().items_center().justify_center().p_4().bg(cx.theme().muted).child(
            v_flex()
                .w_full()
                .max_w(px(360.))
                .gap_3()
                .p_6()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().background)
                .child(div().text_xl().font_semibold().child("ClownNotes"))
                .child(div().text_sm().text_color(cx.theme().muted_foreground).child("Sign in to your workspace"))
                .when(self.fixed_server.is_none(), |this| this.child(Input::new(&self.server)))
                .child(Input::new(&self.username))
                .child(Input::new(&self.password))
                .when_some(self.error.clone(), |this, error| {
                    this.child(div().text_sm().text_color(cx.theme().danger).child(error))
                })
                .child(
                    Button::new("sign-in")
                        .primary()
                        .label(if self.busy { "Signing in…" } else { "Sign in" })
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                ),
        )
    }
}

/// A server address as typed, with the scheme people leave out.
fn with_scheme(address: &str) -> String {
    if address.is_empty() || address.contains("://") {
        return address.to_owned();
    }
    // Plain HTTP is what a server on this machine or the local network speaks.
    let host = address.split(['/', ':']).next().unwrap_or_default();
    let local = host == "localhost"
        || host.ends_with(".local")
        || host.split('.').count() == 4 && host.split('.').all(|part| part.parse::<u8>().is_ok());
    format!("{}://{address}", if local { "http" } else { "https" })
}

#[cfg(test)]
mod tests {
    use super::with_scheme;

    #[test]
    fn a_missing_scheme_is_filled_in() {
        assert_eq!(with_scheme("notes.example.com"), "https://notes.example.com");
        assert_eq!(with_scheme("localhost:8787"), "http://localhost:8787");
        assert_eq!(with_scheme("192.168.1.20:8787/"), "http://192.168.1.20:8787/");
        assert_eq!(with_scheme("http://notes.example.com"), "http://notes.example.com");
        assert_eq!(with_scheme(""), "");
    }
}
