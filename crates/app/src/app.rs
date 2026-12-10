//! The window's root view: decides between the sign-in screen, the workspace
//! and a public link.

use clown_core::{GithubFinishRequest, LoginResponse, MeResponse, SERVER_NAME, ServerInfo};
use futures::StreamExt as _;
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::*;

use crate::login::{LoginView, OpenLocal, SignedIn};
use crate::net::{self, Api, Launch, NetError, Route};
use crate::shared::SharedView;
use crate::workspace::{SignedOut, Workspace};

pub const SETTING_SERVER: &str = "server";
pub const SETTING_TOKEN: &str = "token";
/// `local` while the desktop app is on local notes instead of a server.
pub const SETTING_MODE: &str = "mode";

enum Screen {
    /// Finding the server and checking a remembered session.
    Starting,
    Login(Entity<LoginView>),
    Main(Entity<Workspace>),
    /// A public link: read-only, no account.
    Shared(Entity<SharedView>),
}

pub struct ClownApp {
    screen: Screen,
    /// The server address to sign in to, or to offer on the sign-in screen.
    server: String,
    /// Whether the client was served by its server, which then is the only
    /// one it talks to. Otherwise the person signing in names the server.
    server_is_fixed: bool,
    /// Where to go once signed in: what the address asked for.
    route: Route,
    _subscription: Option<Subscription>,
    /// Saves local notes once more when the app quits.
    _on_quit: Option<Subscription>,
}

impl ClownApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let launch = net::launch();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            // A browser client asks the place it was loaded from whether that
            // is a ClownNotes server. A static host is not, and answers with
            // an error or with something that is not this.
            let mut served_by = None;
            if let Some(origin) = &launch.origin {
                let info = Api::new(origin, None, executor).get::<ServerInfo>("/api/info").await;
                if info.is_ok_and(|info| info.name == SERVER_NAME) {
                    served_by = Some(origin.clone());
                }
            }
            let _ = this.update_in(cx, |this, window, cx| this.start(launch, served_by, window, cx));
        })
        .detach();
        cx.observe_window_appearance(window, |_, window, cx| crate::theme::apply(window, cx)).detach();
        // Back, Forward and addresses typed over the current one.
        let mut routes = net::route_changes();
        cx.spawn_in(window, async move |this, cx| {
            while let Some(route) = routes.next().await {
                if this.update_in(cx, |this, window, cx| this.go_to(route, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            screen: Screen::Starting,
            server: String::new(),
            server_is_fixed: false,
            route: Route::Home,
            _subscription: None,
            _on_quit: None,
        }
    }

    fn start(&mut self, launch: Launch, served_by: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.server_is_fixed = served_by.is_some();
        let named_by_link = match &launch.route {
            Route::Share { server, .. } => server.clone(),
            _ => None,
        };
        self.server = served_by
            .or(named_by_link)
            .or_else(|| net::load_setting(SETTING_SERVER))
            .unwrap_or_else(net::default_server);
        let api = |token| Api::new(&self.server, token, cx.background_executor().clone());

        if let Route::Share { .. } = &launch.route {
            let api = api(None);
            let shared = cx.new(|cx| SharedView::new(api, launch.route, window, cx));
            self.screen = Screen::Shared(shared);
            cx.notify();
            return;
        }
        if let Route::GithubTicket { ticket } = launch.route {
            self.finish_github(api(None), ticket, window, cx);
            return;
        }
        self.route = launch.route;
        if net::load_setting(SETTING_MODE).as_deref() == Some("local") {
            self.open_local(window, cx);
            return;
        }
        match net::load_setting(SETTING_TOKEN).filter(|_| !self.server.is_empty()) {
            Some(token) => {
                // Resume the remembered session if the server still accepts it.
                let api = api(Some(token));
                cx.spawn_in(window, async move |this, cx| {
                    let me = api.get::<MeResponse>("/api/me").await;
                    let _ = this.update_in(cx, |this, window, cx| match me {
                        Ok(me) => this.show_workspace(api, me, window, cx),
                        Err(error) => {
                            if error == NetError::Unauthorized {
                                net::save_setting(SETTING_TOKEN, None);
                            }
                            let notice = (error != NetError::Unauthorized).then(|| error.to_string());
                            this.show_login(notice, window, cx);
                        }
                    });
                })
                .detach();
            }
            None => self.show_login(None, window, cx),
        }
    }

    /// Back from GitHub with a one-time ticket: swaps it for a session.
    fn finish_github(&mut self, api: Api, ticket: String, window: &mut Window, cx: &mut Context<Self>) {
        // The ticket must not stay in the address bar or in the history.
        net::set_route(&Route::Home, false);
        if self.server.is_empty() {
            self.show_login(Some("Enter the server address, then sign in with GitHub again.".into()), window, cx);
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let login: LoginResponse = api.post("/api/auth/github/finish", &GithubFinishRequest { ticket }).await?;
                let api = api.with_token(Some(login.token));
                let me: MeResponse = api.get("/api/me").await?;
                Ok::<_, NetError>((api, me))
            }
            .await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok((api, me)) => this.signed_in(api, me, window, cx),
                Err(error) => this.show_login(Some(error.to_string()), window, cx),
            });
        })
        .detach();
    }

    /// Opens local notes: the workspaces kept on this computer, no server.
    fn open_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(not(target_family = "wasm"))]
        match crate::local::LocalBackend::open_default() {
            Ok(backend) => {
                net::save_setting(SETTING_MODE, Some("local"));
                let saver = backend.clone();
                self._on_quit = Some(cx.on_app_quit(move |_, _| {
                    saver.flush();
                    async {}
                }));
                let api = Api::local(backend, cx.background_executor().clone());
                cx.spawn_in(window, async move |this, cx| {
                    let me = api.get::<MeResponse>("/api/me").await;
                    let _ = this.update_in(cx, |this, window, cx| match me {
                        Ok(me) => this.show_workspace(api, me, window, cx),
                        Err(error) => this.show_login(Some(error.to_string()), window, cx),
                    });
                })
                .detach();
            }
            Err(error) => {
                net::save_setting(SETTING_MODE, None);
                self.show_login(Some(format!("Could not open local notes: {error}")), window, cx);
            }
        }
        #[cfg(target_family = "wasm")]
        self.show_login(Some("Local notes are only in the desktop app for now.".into()), window, cx);
    }

    /// Keeps a new session and opens the workspace.
    fn signed_in(&mut self, api: Api, me: MeResponse, window: &mut Window, cx: &mut Context<Self>) {
        self.server = api.base().to_owned();
        net::save_setting(SETTING_SERVER, Some(api.base()));
        net::save_setting(SETTING_TOKEN, api.token());
        self.show_workspace(api, me, window, cx);
    }

    /// Follows a route that came from the browser, not from a click in the app.
    fn go_to(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        match (&self.screen, &route) {
            (Screen::Shared(view), Route::Share { token, .. }) if view.read(cx).token() == token => {
                view.update(cx, |view, cx| view.go_to(route, window, cx));
            }
            (Screen::Main(workspace), route) if !matches!(route, Route::Share { .. }) => {
                let route = route.clone();
                workspace.update(cx, |workspace, cx| workspace.go_to(route, window, cx));
            }
            // Not signed in yet: go there once that is done.
            (Screen::Login(_) | Screen::Starting, route) if !matches!(route, Route::Share { .. }) => self.route = route.clone(),
            // Between a public link and the workspace the whole client changes.
            _ => net::reload(),
        }
    }

    fn show_login(&mut self, notice: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let (server, fixed) = (self.server.clone(), self.server_is_fixed);
        let login = cx.new(|cx| LoginView::new(notice, server, fixed, window, cx));
        self._subscription = Some(cx.subscribe_in(&login, window, |this, _, event: &SignedIn, window, cx| {
            this.signed_in(event.api.clone(), event.me.clone(), window, cx);
        }));
        cx.subscribe_in(&login, window, |this, _, _: &OpenLocal, window, cx| {
            // A page remembered from a server is not in local notes.
            this.route = Route::Home;
            this.open_local(window, cx);
        })
        .detach();
        self.screen = Screen::Login(login);
        cx.notify();
    }

    fn show_workspace(&mut self, api: Api, me: MeResponse, window: &mut Window, cx: &mut Context<Self>) {
        let route = std::mem::take(&mut self.route);
        let workspace = cx.new(|cx| Workspace::new(api, me, route, window, cx));
        self._subscription = Some(cx.subscribe_in(&workspace, window, |this, _, event: &SignedOut, window, cx| {
            net::save_setting(SETTING_TOKEN, None);
            net::save_setting(SETTING_MODE, None);
            if this._on_quit.take().is_some() {
                // Leaving local notes: what was open there means nothing to a server.
                net::save_setting(crate::workspace::SETTING_ORG, None);
                net::set_route(&Route::Home, false);
            }
            this.show_login(event.notice.clone(), window, cx);
        }));
        self.screen = Screen::Main(workspace);
        cx.notify();
    }
}

impl Render for ClownApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.screen {
            Screen::Starting => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child("Connecting…")
                .into_any_element(),
            Screen::Login(view) => view.clone().into_any_element(),
            Screen::Main(view) => view.clone().into_any_element(),
            Screen::Shared(view) => view.clone().into_any_element(),
        };
        div()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .font_family(cx.theme().font_family.clone())
            .child(content)
    }
}
