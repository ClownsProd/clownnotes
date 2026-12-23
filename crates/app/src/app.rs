//! The window's root view: decides between the sign-in screen, the workspace
//! and a public link.

use clown_core::{GithubFinishRequest, LoginResponse, MeResponse, SERVER_NAME, ServerInfo};
use futures::StreamExt as _;
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::*;

use crate::accounts::{self, Account, Kind};
use crate::login::{Cancelled, LoginView, OpenAccount, OpenDrive, OpenLocal, SignedIn};
use crate::net::{self, Api, Launch, NetError, Route};
use crate::shared::SharedView;
use crate::workspace::{SETTING_ORG, SignedOut, SwitchAccount, Workspace};

pub const SETTING_SERVER: &str = "server";
pub const SETTING_TOKEN: &str = "token";
/// `local` while the desktop app is on local notes instead of a server,
/// `drive` while it is on notes synced through Google Drive.
pub const SETTING_MODE: &str = "mode";

enum Screen {
    /// Finding the server and checking a remembered session, or loading.
    Starting(SharedString),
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
    /// The account open now, once its workspace shows.
    account: Option<Account>,
    /// While adding an account: the one left for it, to return to on Cancel.
    adding_from: Option<Account>,
    _subscription: Option<Subscription>,
    /// Saves local notes at once when the app quits or goes to the
    /// background (Android may end it there without a word).
    _saving: Vec<Subscription>,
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
            screen: Screen::Starting("Connecting…".into()),
            server: String::new(),
            server_is_fixed: false,
            route: Route::Home,
            account: None,
            adding_from: None,
            _subscription: None,
            _saving: Vec::new(),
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
        self.open_saved(window, cx);
    }

    /// Opens the account the settings describe: local notes, Drive notes,
    /// or the server with the remembered session (the sign-in screen when
    /// there is none).
    fn open_saved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match net::load_setting(SETTING_MODE).as_deref() {
            Some("local") => return self.open_local(window, cx),
            Some("drive") => return self.open_drive(window, cx),
            _ => {}
        }
        match net::load_setting(SETTING_TOKEN).filter(|_| !self.server.is_empty()) {
            Some(token) => {
                // Resume the remembered session if the server still accepts it.
                let api = Api::new(&self.server, Some(token.clone()), cx.background_executor().clone());
                cx.spawn_in(window, async move |this, cx| {
                    let me = api.get::<MeResponse>("/api/me").await;
                    let _ = this.update_in(cx, |this, window, cx| match me {
                        Ok(me) => this.show_workspace(api, me, window, cx),
                        Err(error) => {
                            if error == NetError::Unauthorized {
                                net::save_setting(SETTING_TOKEN, None);
                                accounts::drop_token(&token);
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
                self.keep_saving(&backend, window, cx);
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

    /// Writes local notes to disk when the app quits, and when its window
    /// stops being the active one: on a phone that is going to the
    /// background, after which the system may end the app at any time.
    /// (Otherwise they are written every half second.)
    #[cfg(not(target_family = "wasm"))]
    fn keep_saving(&mut self, backend: &std::sync::Arc<crate::local::LocalBackend>, window: &mut Window, cx: &mut Context<Self>) {
        let on_quit = backend.clone();
        let on_pause = backend.clone();
        self._saving = vec![
            cx.on_app_quit(move |_, _| {
                on_quit.flush();
                async {}
            }),
            cx.observe_window_activation(window, move |_, window, _| {
                if !window.is_window_active() {
                    on_pause.flush();
                }
            }),
        ];
    }

    /// Opens notes synced through Google Drive: the signed-in account's
    /// copy on this computer, at once, while sync catches up in the
    /// background. The first time on this computer, the notes are first
    /// loaded from Drive (or a first workspace is made when there are none).
    fn open_drive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(not(target_family = "wasm"))]
        {
            use crate::sync;
            let leave = |this: &mut Self, message: String, window: &mut Window, cx: &mut Context<Self>| {
                net::save_setting(SETTING_MODE, None);
                this._saving.clear();
                this.show_login(Some(message), window, cx);
            };
            let Some((grant, account)) = sync::saved_account().and_then(|account| Some((sync::saved_grant(&account)?, account)))
            else {
                return leave(self, "Sign in to Google to open your notes.".into(), window, cx);
            };
            let Some(root) = sync::account_root(&account) else {
                return leave(self, "This system has no data folder.".into(), window, cx);
            };
            let backend = match crate::local::LocalBackend::open(root.clone(), false) {
                Ok(backend) => backend,
                Err(error) => return leave(self, format!("Could not open your notes: {error}"), window, cx),
            };
            net::save_setting(SETTING_MODE, Some("drive"));
            backend.set_user(clown_core::User {
                id: account.id.clone(),
                username: account.email.clone(),
                display_name: if account.name.is_empty() { account.email.clone() } else { account.name.clone() },
                is_admin: false,
                disabled: false,
                github_login: None,
                key_orgs: None,
            });
            let drive = std::sync::Arc::new(crate::drive::DriveHttp::new(grant.clone(), None));
            backend.set_sync(sync::start(&backend, &root, drive, grant, account));
            self.keep_saving(&backend, window, cx);
            let ready = !backend.spaces().is_empty();
            if !ready {
                self.screen = Screen::Starting("Loading your notes from Google Drive…".into());
                cx.notify();
            }
            let api = Api::local(backend.clone(), cx.background_executor().clone());
            cx.spawn_in(window, async move |this, cx| {
                // The first time here: wait for Drive's answer.
                if !ready {
                    loop {
                        match backend.first_sync() {
                            None => cx.background_executor().timer(std::time::Duration::from_millis(200)).await,
                            Some(Ok(())) => {
                                backend.ensure_space();
                                break;
                            }
                            Some(Err(error)) => {
                                let message = format!("Could not load your notes from Google Drive: {error}");
                                let _ = this.update_in(cx, |this, window, cx| leave(this, message, window, cx));
                                return;
                            }
                        }
                    }
                }
                drop(backend);
                let me = api.get::<MeResponse>("/api/me").await;
                let _ = this.update_in(cx, |this, window, cx| match me {
                    Ok(me) => this.show_workspace(api, me, window, cx),
                    Err(error) => leave(this, error.to_string(), window, cx),
                });
            })
            .detach();
        }
        #[cfg(target_family = "wasm")]
        self.show_login(Some("Google Drive notes are only in the desktop app for now.".into()), window, cx);
    }

    /// Keeps a new session and opens the workspace.
    fn signed_in(&mut self, api: Api, me: MeResponse, window: &mut Window, cx: &mut Context<Self>) {
        self.server = api.base().to_owned();
        net::save_setting(SETTING_MODE, None);
        net::save_setting(SETTING_SERVER, Some(api.base()));
        net::save_setting(SETTING_TOKEN, api.token());
        // Signing in again to an account known here returns to what it had open.
        let known = accounts::find_server(api.base(), &me.user.id);
        net::save_setting(SETTING_ORG, known.as_ref().and_then(|account| account.org.as_deref()));
        if self.route == Route::Home
            && let Some(route) = known.and_then(|account| account.route)
        {
            self.route = Route::parse(&route);
        }
        self.show_workspace(api, me, window, cx);
    }

    /// Leaves the open account: remembers what it had open, and closes it
    /// (local notes are saved as they go).
    fn leave(&mut self, cx: &mut Context<Self>) {
        if let (Some(account), Screen::Main(workspace)) = (self.account.take(), &self.screen) {
            let workspace = workspace.read(cx);
            accounts::remember_open(&account, workspace.org_id(), Some(workspace.route(cx).fragment()));
        }
        self.screen = Screen::Starting("Opening…".into());
        self._subscription = None;
        self._saving.clear();
        crate::media::clear_source(cx);
        crate::embeds::clear_source(cx);
        cx.notify();
    }

    /// Opens another account where it was left.
    fn switch_to(&mut self, account: Account, window: &mut Window, cx: &mut Context<Self>) {
        self.leave(cx);
        self.adding_from = None;
        // What it had open is in its stored entry (the copy given may be older).
        let account = accounts::load().into_iter().find(|stored| stored.same(&account)).unwrap_or(account);
        let mode = match account.kind {
            Kind::Server => None,
            Kind::Local => Some("local"),
            Kind::Drive => Some("drive"),
        };
        net::save_setting(SETTING_MODE, mode);
        if account.kind == Kind::Server {
            self.server = account.server.clone();
            net::save_setting(SETTING_SERVER, Some(&account.server));
            net::save_setting(SETTING_TOKEN, account.token.as_deref());
        }
        net::save_setting(SETTING_ORG, account.org.as_deref());
        self.route = account.route.as_deref().map(Route::parse).unwrap_or_default();
        net::set_route(&self.route, false);
        self.open_saved(window, cx);
    }

    /// Shows the sign-in screen for another account, with Cancel back to
    /// this one. Until a sign-in succeeds the settings still name this one,
    /// so quitting meanwhile reopens it.
    fn add_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.adding_from = self.account.clone();
        self.leave(cx);
        self.route = Route::Home;
        self.show_login(None, window, cx);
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
            (Screen::Login(_) | Screen::Starting(_), route) if !matches!(route, Route::Share { .. }) => self.route = route.clone(),
            // Between a public link and the workspace the whole client changes.
            _ => net::reload(),
        }
    }

    fn show_login(&mut self, notice: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let adding = self.adding_from.is_some();
        // A new account starts from an empty address, not the one left.
        let server = if adding && !self.server_is_fixed { String::new() } else { self.server.clone() };
        let fixed = self.server_is_fixed;
        // Accounts kept here open with one click (local notes have their own button).
        let saved = if fixed { Vec::new() } else { accounts::offered_here() };
        let saved = saved.into_iter().filter(|account| account.kind != Kind::Local).collect();
        let login = cx.new(|cx| LoginView::new(notice, server, fixed, saved, adding, window, cx));
        self._subscription = Some(cx.subscribe_in(&login, window, |this, _, event: &SignedIn, window, cx| {
            this.signed_in(event.api.clone(), event.me.clone(), window, cx);
        }));
        cx.subscribe_in(&login, window, |this, _, _: &OpenLocal, window, cx| {
            let local = accounts::load().into_iter().find(|account| account.kind == Kind::Local);
            this.switch_to(local.unwrap_or_else(Account::local), window, cx);
        })
        .detach();
        cx.subscribe_in(&login, window, |this, _, _: &OpenDrive, window, cx| {
            // The Google account signed in to: where it was left if it is
            // the one this device knew.
            #[cfg(not(target_family = "wasm"))]
            let email = crate::sync::saved_account().map(|account| account.email).unwrap_or_default();
            #[cfg(target_family = "wasm")]
            let email = String::new();
            let known = accounts::load().into_iter().find(|account| account.kind == Kind::Drive && account.name == email);
            this.switch_to(known.unwrap_or_else(|| Account::drive(&email)), window, cx);
        })
        .detach();
        cx.subscribe_in(&login, window, |this, _, event: &OpenAccount, window, cx| {
            this.switch_to(event.0.clone(), window, cx);
        })
        .detach();
        cx.subscribe_in(&login, window, |this, _, _: &Cancelled, window, cx| {
            if let Some(account) = this.adding_from.take() {
                this.switch_to(account, window, cx);
            }
        })
        .detach();
        self.screen = Screen::Login(login);
        cx.notify();
    }

    fn show_workspace(&mut self, api: Api, me: MeResponse, window: &mut Window, cx: &mut Context<Self>) {
        let account = if !api.is_local() {
            Account::server(api.base(), &me.user.id, &me.user.username, api.token().map(str::to_owned))
        } else if net::load_setting(SETTING_MODE).as_deref() == Some("drive") {
            Account::drive(&me.user.username)
        } else {
            Account::local()
        };
        accounts::remember(&account);
        self.adding_from = None;
        // A client served by its server stays with it: nothing to switch to.
        let can_switch = !self.server_is_fixed;
        self.account = Some(account.clone());
        let route = std::mem::take(&mut self.route);
        let workspace = cx.new(|cx| Workspace::new(api, me, route, account, can_switch, window, cx));
        self._subscription = Some(cx.subscribe_in(&workspace, window, |this, _, event: &SignedOut, window, cx| {
            let account = this.account.clone();
            this.leave(cx);
            net::save_setting(SETTING_TOKEN, None);
            match account {
                // The server rejected the session: signing in again returns to what was open.
                Some(account) if account.kind == Kind::Server && event.notice.is_some() => {
                    if let Some(token) = &account.token {
                        accounts::drop_token(token);
                    }
                }
                Some(account) if account.kind == Kind::Server => accounts::forget(&account),
                Some(account) if account.kind == Kind::Drive => {
                    #[cfg(not(target_family = "wasm"))]
                    crate::sync::forget_sign_in();
                    accounts::forget(&account);
                }
                _ => {}
            }
            net::save_setting(SETTING_MODE, None);
            net::save_setting(SETTING_ORG, None);
            this.route = Route::Home;
            net::set_route(&Route::Home, false);
            this.show_login(event.notice.clone(), window, cx);
        }));
        cx.subscribe_in(&workspace, window, |this, _, event: &SwitchAccount, window, cx| match &event.to {
            Some(account) => this.switch_to(account.clone(), window, cx),
            None => this.add_account(window, cx),
        })
        .detach();
        self.screen = Screen::Main(workspace);
        cx.notify();
    }
}

impl Render for ClownApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(target_os = "android")]
        system_bar_icons(cx.theme().mode.is_dark());
        let content = match &self.screen {
            Screen::Starting(message) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child(message.clone())
                .into_any_element(),
            Screen::Login(view) => view.clone().into_any_element(),
            Screen::Main(view) => view.clone().into_any_element(),
            Screen::Shared(view) => view.clone().into_any_element(),
        };
        // On a phone the window runs under the status bar, the navigation
        // bar and the keyboard; the content keeps clear of them (zero on
        // desktop and in the browser).
        let insets = window.insets().effective();
        div()
            .size_full()
            .pt(insets.top)
            .pb(insets.bottom)
            .pl(insets.left)
            .pr(insets.right)
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .font_family(cx.theme().font_family.clone())
            .child(content)
    }
}

/// Dark status-bar and navigation-bar icons on the light theme, light ones
/// on the dark theme. Only tells Android when the theme changed.
#[cfg(target_os = "android")]
fn system_bar_icons(dark_theme: bool) {
    use gpui_mobile::{StatusBarContentStyle, SystemChromeStyle};
    thread_local!(static APPLIED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) });
    if APPLIED.with(|applied| applied.replace(Some(dark_theme))) == Some(dark_theme) {
        return;
    }
    let icons = if dark_theme { StatusBarContentStyle::Light } else { StatusBarContentStyle::Dark };
    let style = SystemChromeStyle { status_bar_style: icons, ..Default::default() };
    gpui_mobile::set_system_chrome_with_navigation_bar_style(&style, icons);
}
