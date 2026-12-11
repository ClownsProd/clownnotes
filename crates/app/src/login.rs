//! The sign-in screen.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clown_core::{LoginRequest, LoginResponse, MeResponse, ServerInfo};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::accounts::Account;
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
    /// The server address that offers signing in with GitHub, once asked.
    github: Option<String>,
    /// Asking a typed server address whether it offers GitHub.
    _github_check: Option<Task<()>>,
    /// The desktop app waiting for a sign-in in the system browser.
    waiting: Option<Task<()>>,
    /// Whom the sign-in in the browser is with: GitHub or Google.
    waiting_for: &'static str,
    /// Stops waiting for Google's answer.
    cancel: Option<Arc<AtomicBool>>,
    /// The Google OAuth client to use instead of the built-in one.
    google_client: Entity<InputState>,
    google_secret: Entity<InputState>,
    show_google_client: bool,
    /// Accounts kept on this device, to open without signing in.
    saved: Vec<Account>,
    /// Adding an account from the menu: Cancel returns to the one left.
    cancellable: bool,
    _subscriptions: Vec<Subscription>,
}

/// Asks to use local notes instead of a server (desktop app only).
pub struct OpenLocal;

/// Signed in to Google (the sign-in is in the settings): open the notes
/// synced through Google Drive (desktop app only).
pub struct OpenDrive;

/// Asks to open an account kept on this device.
pub struct OpenAccount(pub Account);

/// Gives up adding an account.
pub struct Cancelled;

impl EventEmitter<SignedIn> for LoginView {}
impl EventEmitter<OpenLocal> for LoginView {}
impl EventEmitter<OpenDrive> for LoginView {}
impl EventEmitter<OpenAccount> for LoginView {}
impl EventEmitter<Cancelled> for LoginView {}

impl LoginView {
    pub fn new(
        notice: Option<String>,
        server: String,
        server_is_fixed: bool,
        saved: Vec<Account>,
        cancellable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let fixed_server = server_is_fixed.then(|| server.clone());
        let server = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Server address, e.g. https://notes.example.com").default_value(server)
        });
        let username = cx.new(|cx| InputState::new(window, cx).placeholder("Username"));
        let password = cx.new(|cx| InputState::new(window, cx).placeholder("Password").masked(true));
        let google_client = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Client ID (….apps.googleusercontent.com)")
                .default_value(net::load_setting("google_client_id").unwrap_or_default())
        });
        let google_secret = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Client secret")
                .masked(true)
                .default_value(net::load_setting("google_client_secret").unwrap_or_default())
        });
        let submit_on_enter = |this: &mut Self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit(window, cx);
            }
        };
        let _subscriptions = vec![
            cx.subscribe_in(&server, window, submit_on_enter),
            cx.subscribe_in(&server, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.check_github(Duration::from_millis(600), window, cx);
                }
            }),
            cx.subscribe_in(&username, window, submit_on_enter),
            cx.subscribe_in(&password, window, submit_on_enter),
        ];
        // Start in the first field that still needs filling in.
        let first = if fixed_server.is_none() && server.read(cx).value().is_empty() { &server } else { &username };
        first.update(cx, |state, cx| state.focus(window, cx));
        let mut view = Self {
            fixed_server,
            server,
            username,
            password,
            busy: false,
            error: notice,
            github: None,
            _github_check: None,
            waiting: None,
            waiting_for: "GitHub",
            cancel: None,
            google_client,
            google_secret,
            show_google_client: false,
            saved,
            cancellable,
            _subscriptions,
        };
        view.check_github(Duration::ZERO, window, cx);
        view
    }

    /// The server address to use: the fixed one, or the one typed.
    fn server_address(&self, cx: &App) -> String {
        match &self.fixed_server {
            Some(server) => server.clone(),
            None => with_scheme(self.server.read(cx).value().trim()),
        }
    }

    /// Asks the server, after `delay` (to let typing settle), whether it
    /// offers signing in with GitHub; the button shows only if it does.
    fn check_github(&mut self, delay: Duration, window: &mut Window, cx: &mut Context<Self>) {
        let server = self.server_address(cx);
        if self.github.as_ref().is_some_and(|github| *github != server) {
            self.github = None;
            cx.notify();
        }
        if server.is_empty() {
            self._github_check = None;
            return;
        }
        let api = Api::new(&server, None, cx.background_executor().clone());
        self._github_check = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let offers = api.get::<ServerInfo>("/api/info").await.is_ok_and(|info| info.github);
            let _ = this.update(cx, |this, cx| {
                this.github = offers.then_some(server);
                cx.notify();
            });
        }));
    }

    /// Signs in with GitHub: a browser client goes to GitHub and comes back
    /// with a ticket (see `app.rs`); the desktop app opens GitHub in the
    /// system browser and asks the server every two seconds whether the
    /// sign-in has finished.
    fn sign_in_with_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(server) = self.github.clone() else { return };
        let server = server.trim_end_matches('/').to_owned();
        #[cfg(target_family = "wasm")]
        {
            let _ = window;
            let Some(client) = net::launch().client else { return };
            // Coming back, the app needs to know which server signed it in.
            net::save_setting(crate::app::SETTING_SERVER, Some(&server));
            let url = format!("{server}/api/auth/github/start?return={}", crate::page::percent_encode(&client));
            net::navigate(&url, cx);
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let (secret, hash) = net::poll_secret();
            net::navigate(&format!("{server}/api/auth/github/start?poll={hash}"), cx);
            self.error = None;
            self.waiting_for = "GitHub";
            let api = Api::new(&server, None, cx.background_executor().clone());
            self.waiting = Some(cx.spawn_in(window, async move |this, cx| {
                let request = clown_core::GithubPollRequest { poll: secret };
                // Up to the five minutes the server keeps a sign-in open.
                let mut outcome = Err(net::NetError::Message("The sign-in with GitHub took too long; try again.".into()));
                for _ in 0..150 {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    match api.post::<Option<LoginResponse>>("/api/auth/github/poll", &request).await {
                        Ok(None) => continue,
                        Ok(Some(login)) => {
                            let api = api.with_token(Some(login.token));
                            outcome = api.get::<MeResponse>("/api/me").await.map(|me| (api, me));
                        }
                        Err(error) => outcome = Err(error),
                    }
                    break;
                }
                let _ = this.update(cx, |this, cx| {
                    this.waiting = None;
                    match outcome {
                        Ok((api, me)) => cx.emit(SignedIn { api, me }),
                        Err(error) => this.error = Some(error.to_string()),
                    }
                    cx.notify();
                });
            }));
            cx.notify();
        }
    }

    /// Keeps the Google client typed in, or forgets it when the field is
    /// left empty (the built-in one is used then).
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    // Android signs in through Google Play services, with no client to choose.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    fn save_google_client(&self, cx: &App) {
        if !self.show_google_client {
            return;
        }
        let id = self.google_client.read(cx).value().trim().to_owned();
        let secret = self.google_secret.read(cx).value().trim().to_owned();
        net::save_setting("google_client_id", Some(id.as_str()).filter(|id| !id.is_empty()));
        net::save_setting("google_client_secret", (!id.is_empty()).then_some(secret.as_str()));
    }

    /// Signs in to Google in the system browser for Drive mode, then
    /// learns which account it is and opens its notes.
    #[cfg(not(target_family = "wasm"))]
    fn sign_in_with_google(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(target_os = "android")]
        return self.sign_in_with_google_on_android(window, cx);
        #[cfg(not(target_os = "android"))]
        self.sign_in_with_google_in_browser(window, cx);
    }

    /// Android: Google Play services shows Google's account chooser and
    /// consent, and hands out an access token; then the account is learnt
    /// from Drive and its notes open.
    #[cfg(target_os = "android")]
    fn sign_in_with_google_on_android(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::drive::{Drive as _, DriveHttp};
        use crate::google::Grant;
        use crate::google_android::{self as phone, Failure};
        use crate::sync;
        self.cancel = None;
        self.waiting_for = "Google";
        self.error = None;
        let (answer, answered) = futures::channel::oneshot::channel();
        std::thread::spawn(move || {
            // `None`: the person closed Google's screens; nothing to say.
            let outcome = match phone::authorize(None, true) {
                Ok(token) => {
                    let expires = std::time::Instant::now() + Duration::from_secs(45 * 60);
                    let drive = DriveHttp::new(Grant::Phone { email: String::new() }, Some((token, expires)));
                    drive.about().map_err(|e| Some(e.to_string()))
                }
                Err(Failure::Cancelled) => Err(None),
                Err(failure) => Err(Some(failure.to_string())),
            };
            let _ = answer.send(outcome);
        });
        self.waiting = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = answered.await.unwrap_or_else(|_| Err(Some("The sign-in stopped.".into())));
            let _ = this.update(cx, |this, cx| {
                this.waiting = None;
                match outcome {
                    Ok(account) => {
                        sync::save_account(Some(&account));
                        cx.emit(OpenDrive);
                    }
                    Err(error) => this.error = error,
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The desktop app: Google's sign-in page in the system browser, which
    /// comes back to a port on this computer.
    #[cfg(not(any(target_family = "wasm", target_os = "android")))]
    fn sign_in_with_google_in_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::drive::{Drive as _, DriveHttp};
        use crate::{google, sync};
        self.save_google_client(cx);
        let Some(client) = google::client() else {
            self.show_google_client = true;
            self.error = Some("This app was built without a Google client. Enter the one you made (see the README).".into());
            cx.notify();
            return;
        };
        let sign_in = match google::SignIn::start(client.clone()) {
            Ok(sign_in) => sign_in,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return;
            }
        };
        net::navigate(&sign_in.url, cx);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.waiting_for = "Google";
        self.error = None;
        let (answer, answered) = futures::channel::oneshot::channel();
        std::thread::spawn(move || {
            let outcome = sign_in.wait(&cancel).and_then(|tokens| {
                let grant = google::Grant::Refresh { client, token: tokens.refresh.clone() };
                let drive = DriveHttp::new(grant, Some((tokens.access.clone(), tokens.expires)));
                let account = drive.about().map_err(|e| e.to_string())?;
                Ok((tokens.refresh, account))
            });
            let _ = answer.send(outcome);
        });
        self.waiting = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = answered.await.unwrap_or_else(|_| Err("The sign-in stopped.".into()));
            let _ = this.update(cx, |this, cx| {
                this.waiting = None;
                this.cancel = None;
                match outcome {
                    Ok((refresh, account)) => {
                        net::save_setting(sync::SETTING_REFRESH, Some(&refresh));
                        sync::save_account(Some(&account));
                        cx.emit(OpenDrive);
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn stop_waiting(&mut self, cx: &mut Context<Self>) {
        self.waiting = None;
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let server = self.server_address(cx);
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
                .child(div().text_sm().text_color(cx.theme().muted_foreground).child(if self.cancellable {
                    "Add an account"
                } else {
                    "Sign in to your workspace"
                }))
                .when(!self.saved.is_empty(), |this| this.child(self.render_saved(cx)))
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
                        .disabled(self.busy || self.waiting.is_some())
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                )
                .when(self.cancellable, |this| {
                    this.child(
                        Button::new("add-cancel")
                            .ghost()
                            .label("Cancel")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stop_waiting(cx);
                                cx.emit(Cancelled);
                            })),
                    )
                })
                .when(self.waiting.is_some(), |this| {
                    this.child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("Finish signing in with {} in your browser…", self.waiting_for)),
                            )
                            .child(
                                Button::new("sign-in-cancel")
                                    .ghost()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| this.stop_waiting(cx))),
                            ),
                    )
                })
                .when(self.github.is_some() && self.waiting.is_none(), |this| {
                    this.child(
                        Button::new("github")
                            .outline()
                            .icon(Icon::new(gpui_kit::assets::IconName::Github))
                            .label("Sign in with GitHub")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| this.sign_in_with_github(window, cx))),
                    )
                })
                // The desktop app also works without any server.
                .when(cfg!(not(target_family = "wasm")), |this| {
                    this.child(
                        v_flex()
                            .gap_1()
                            .pt_2()
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .child(
                                Button::new("local")
                                    .ghost()
                                    .label("Use without a server")
                                    .disabled(self.busy || self.waiting.is_some())
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenLocal))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .text_center()
                                    .child(format!("Notes stay on {}.", crate::ui::THIS_DEVICE)),
                            )
                            .child(self.render_google(cx)),
                    )
                }),
        )
    }
}

impl LoginView {
    /// The accounts kept here, each a button that opens it.
    fn render_saved(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy || self.waiting.is_some();
        v_flex()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child("Open an account on this device"))
            .children(self.saved.iter().enumerate().map(|(i, account)| {
                let account = account.clone();
                Button::new(("saved-account", i))
                    .outline()
                    .label(account.label())
                    .disabled(busy)
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(OpenAccount(account.clone()))))
            }))
    }

    /// Drive mode: the button, and the Google client to use, when asked for.
    fn render_google(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy || self.waiting.is_some();
        v_flex()
            .gap_1()
            .pt_1()
            .child(
                Button::new("google-drive")
                    .ghost()
                    .label("Use Google Drive")
                    .disabled(busy)
                    .on_click(cx.listener(|_this, _, _window, _cx| {
                        #[cfg(not(target_family = "wasm"))]
                        _this.sign_in_with_google(_window, _cx);
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .text_center()
                    .child(format!("Notes stay on {} and sync through your Google Drive.", crate::ui::THIS_DEVICE)),
            )
            // Android has no client to choose: Play services finds the app's
            // own by its package and signing key.
            .when(!cfg!(target_os = "android"), |this| this.child(
                h_flex().justify_center().child(
                    Button::new("google-client")
                        .ghost()
                        .xsmall()
                        .label(if self.show_google_client { "Hide Google client" } else { "Google client…" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_google_client = !this.show_google_client;
                            cx.notify();
                        })),
                ),
            ))
            .when(self.show_google_client, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Leave empty to use the one this app came with."),
                )
                .child(Input::new(&self.google_client).small())
                .child(Input::new(&self.google_secret).small())
            })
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
