//! The signed-in screen: organization switcher, page tree and the open page.

use std::collections::HashSet;
use std::time::Duration;

use clown_core::inbox::{Notice, NoticeKind};
use clown_core::proto::{ClientMsg, ServerMsg, b64_decode, b64_encode};
use clown_core::search::Query;
use clown_core::tree::{self, TreeRow};
use clown_core::*;
use futures::StreamExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::accounts::{self, Account};
use crate::admin::AdminView;
use crate::comments::Spot;
use crate::graph::{GraphEvent, GraphView};
use crate::inbox::{InboxEvent, InboxView};
use crate::net::{self, Api, NetError, Route, Socket, SocketEvent, SyncState, SyncStatus};
use crate::page::{Mode, PageEvent, PageView};
use crate::switcher::{Act, Chosen, Entry, Switcher};
use crate::tasks::{TasksEvent, TasksView};
use crate::theme;
use crate::ui::{self, PagePicker, Picked};

pub(crate) const SETTING_ORG: &str = "org";
const SIDEBAR_WIDTH: f32 = 272.;
/// How often the connection to the server is checked while the window is in front.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// How long the server has to answer a ping.
const PING_TIMEOUT: Duration = Duration::from_secs(10);

const CONTEXT: &str = "Workspace";

actions!(workspace, [GoBack, OpenSwitcher]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        // Android's Back button reaches GPUI as Escape.
        KeyBinding::new("escape", GoBack, Some(CONTEXT)),
        // Ctrl on Linux and Windows, Cmd on a Mac; a browser may be on either.
        KeyBinding::new("ctrl-k", OpenSwitcher, Some(CONTEXT)),
        KeyBinding::new("cmd-k", OpenSwitcher, Some(CONTEXT)),
    ]);
    // A browser prints with this one.
    if !cfg!(target_family = "wasm") {
        cx.bind_keys([
            KeyBinding::new("ctrl-p", OpenSwitcher, Some(CONTEXT)),
            KeyBinding::new("cmd-p", OpenSwitcher, Some(CONTEXT)),
        ]);
    }
}

/// Emitted when the session ends, by choice or because the server rejected it.
pub struct SignedOut {
    pub notice: Option<String>,
}

/// Asks to open another account, or (with `None`) to add one.
pub struct SwitchAccount {
    pub to: Option<Account>,
}

enum Main {
    Empty,
    Page(Entity<PageView>),
    Admin(Entity<AdminView>),
    Graph(Entity<GraphView>),
    Tasks(Entity<TasksView>),
}

/// A page being dragged in the sidebar.
#[derive(Clone)]
struct DraggedPage {
    id: Id,
    title: SharedString,
}

impl Render for DraggedPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .text_sm()
            .child(self.title.clone())
    }
}

pub struct Workspace {
    api: Api,
    me: User,
    /// The account this is, shown at the bottom of the sidebar.
    account: Account,
    /// Whether the account menu offers the other accounts on this device.
    can_switch: bool,
    orgs: Vec<Org>,
    org: Option<Org>,
    pages: Vec<PageMeta>,
    /// Pages that have a public link of their own.
    shared: HashSet<Id>,
    expanded: HashSet<Id>,
    main: Main,
    /// Where the address asked to go, until the pages needed for it are here.
    wanted: Option<Route>,
    /// On a narrow window: whether the page list is shown instead of what is open.
    navigation_open: bool,
    /// Holds the focus while nothing in the workspace has it, so that keys
    /// (Android's Back among them) still reach the workspace's own actions.
    focus: FocusHandle,
    /// The dialog for choosing a page's new parent, while it is open.
    picker: Option<(Entity<PagePicker>, Subscription)>,
    /// What the user was told about; local notes have nobody to tell it.
    inbox: Option<(Entity<InboxView>, Subscription)>,
    /// Where on which page to go once that page is open.
    spot: Option<(Id, Spot)>,
    /// The quick switcher, while it is open.
    switcher: Option<(Entity<Switcher>, Subscription)>,
    socket: Option<Socket>,
    connected: bool,
    /// Counts what the connection has brought, so that a ping can tell
    /// whether it still works.
    heard: u64,
    search: Entity<InputState>,
    hits: Option<Vec<SearchHit>>,
    /// Whether the server offers signing in with GitHub (and so linking).
    github: bool,
    /// The desktop app watching for a GitHub link made in the browser.
    _github_task: Option<Task<()>>,
    /// Local notes: whether and how they sync with Google Drive.
    sync: SyncStatus,
    _sync_task: Option<Task<()>>,
    _page_events: Option<Subscription>,
    _admin_events: Option<Subscription>,
    _graph_events: Option<Subscription>,
    _tasks_events: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
    _socket_task: Option<Task<()>>,
    _ping_task: Option<Task<()>>,
    _heartbeat: Option<Task<()>>,
    _search_task: Option<Task<()>>,
    _drop_task: Task<()>,
}

impl EventEmitter<SignedOut> for Workspace {}
impl EventEmitter<SwitchAccount> for Workspace {}

impl Workspace {
    pub fn new(
        api: Api,
        me: MeResponse,
        route: Route,
        account: Account,
        can_switch: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let remembered = net::load_setting(SETTING_ORG);
        let org = me
            .orgs
            .iter()
            .find(|org| Some(&org.id) == remembered.as_ref())
            .or_else(|| me.orgs.first())
            .cloned();
        // Remembered from the first sign-in on, so that an organization
        // created later does not become the one the app opens with.
        if let Some(org) = &org {
            net::save_setting(SETTING_ORG, Some(&org.id));
        }
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search pages"));
        crate::media::set_source(api.clone(), None, cx);
        crate::embeds::set_source(api.clone(), None, cx);
        // In the browser, files dropped or pasted anywhere go into the open
        // page: into its note, or on its whiteboard where they were dropped.
        let mut dropped = net::dropped_files();
        let _drop_task = cx.spawn_in(window, async move |this, cx| {
            while let Some(net::Dropped { files, at }) = dropped.next().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    if let Main::Page(page) = &this.main {
                        page.update(cx, |page, cx| {
                            if page.is_board() {
                                let at = page.drop_point(at.map(|(x, y)| point(px(x), px(y))));
                                page.upload_onto_board(files, at, window, cx);
                            } else {
                                page.upload(files, window, cx);
                            }
                        });
                    }
                });
            }
        });
        let _subscriptions = vec![
            cx.subscribe_in(&search, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.run_search(window, cx);
                }
            }),
            // What had the focus is gone (the sign-in form, a page that
            // closed): the workspace's own keys must go on working.
            cx.on_focus_lost(window, |this, window, cx| window.focus(&this.focus, cx)),
        ];
        let mut this = Self {
            api,
            me: me.user,
            account,
            can_switch,
            orgs: me.orgs,
            org,
            pages: Vec::new(),
            shared: HashSet::new(),
            expanded: HashSet::new(),
            main: Main::Empty,
            wanted: Some(route).filter(|route| *route != Route::Home),
            navigation_open: false,
            focus: cx.focus_handle(),
            picker: None,
            inbox: None,
            spot: None,
            switcher: None,
            socket: None,
            connected: false,
            heard: 0,
            search,
            hits: None,
            github: false,
            _github_task: None,
            sync: SyncStatus::default(),
            _sync_task: None,
            _page_events: None,
            _admin_events: None,
            _graph_events: None,
            _tasks_events: None,
            _subscriptions,
            _socket_task: None,
            _ping_task: None,
            _heartbeat: None,
            _search_task: None,
            _drop_task,
        };
        this.connect(window, cx);
        this.reload_pages(window, cx);
        // Not the last account's.
        crate::people::set(Vec::new(), cx);
        this.reload_people(cx);
        if !this.api.is_local() {
            let api = this.api.clone();
            let view = cx.new(|cx| InboxView::new(api, cx));
            cx.observe(&view, |_, _, cx| cx.notify()).detach();
            let events = cx.subscribe_in(&view, window, |this, _, event: &InboxEvent, window, cx| match event {
                InboxEvent::Open(notice) => this.open_notice(notice, window, cx),
                InboxEvent::Failed(error) => this.fail(error.clone(), window, cx),
            });
            this.inbox = Some((view, events));
        }
        if this.api.is_local() {
            this.watch_sync(window, cx);
        } else {
            this.watch_connection(window, cx);
        }
        let api = this.api.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(info) = api.get::<ServerInfo>("/api/info").await {
                let _ = this.update(cx, |this, _| this.github = info.github);
            }
        })
        .detach();
        if this.org.is_none() {
            // No pages will arrive to wait for.
            this.follow_wanted(window, cx);
        }
        this
    }

    // ---- The address ----

    /// The organization open, to return to.
    pub(crate) fn org_id(&self) -> Option<String> {
        self.org.as_ref().map(|org| org.id.clone())
    }

    /// The route of what is on screen.
    pub(crate) fn route(&self, cx: &App) -> Route {
        match &self.main {
            Main::Empty => Route::Home,
            Main::Admin(_) => Route::Admin,
            Main::Graph(_) => Route::Graph,
            Main::Tasks(_) => Route::Tasks,
            Main::Page(view) => {
                let view = view.read(cx);
                // The page's usual mode needs no mention in the address.
                let board = (view.is_board() != view.page.whiteboard).then_some(view.is_board());
                Route::Page { id: view.page.id.clone(), board }
            }
        }
    }

    /// Puts what is on screen into the address. `push` makes it a step that
    /// Back returns from; otherwise it replaces the current one.
    fn record(&self, push: bool, cx: &App) {
        if self.wanted.is_none() {
            net::set_route(&self.route(cx), push);
        }
    }

    /// Goes where the browser's address now points: Back, Forward, or an
    /// address typed in. The address is already right, so nothing is recorded.
    pub fn go_to(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        if route == self.route(cx) {
            return;
        }
        self.wanted = Some(route);
        self.follow_wanted(window, cx);
    }

    /// Opens what the address asked for, once the current pages are known.
    fn follow_wanted(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(route) = self.wanted.take() else { return };
        match route {
            Route::Home | Route::Share { .. } | Route::GithubTicket { .. } => self.main_to_empty(cx),
            Route::Admin if self.me.is_admin || self.api.is_local() => self.show_admin(window, cx),
            Route::Admin => self.record(false, cx),
            Route::Graph if self.org.is_some() => {
                self.show_graph(None, window, cx);
            }
            Route::Tasks if self.org.is_some() => self.show_tasks(window, cx),
            Route::Graph | Route::Tasks => self.record(false, cx),
            Route::Page { id, board } => {
                if self.show_page(&id, board, window, cx) {
                    return;
                }
                // Not in this organization: it may be in another of the user's.
                let api = self.api.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let found = api.get::<PageMeta>(&format!("/api/pages/{id}")).await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        let org = found.ok().and_then(|page| this.orgs.iter().find(|org| org.id == page.org_id).cloned());
                        match org {
                            Some(org) if this.org.as_ref().map(|o| &o.id) != Some(&org.id) => {
                                this.wanted = Some(Route::Page { id, board });
                                this.enter_org(org, window, cx);
                            }
                            _ => {
                                window.push_notification(
                                    (NotificationType::Warning, "That page does not exist any more, or you cannot open it."),
                                    cx,
                                );
                                this.record(false, cx);
                            }
                        }
                    });
                })
                .detach();
            }
        }
    }

    // ---- Errors ----

    fn fail(&mut self, error: NetError, window: &mut Window, cx: &mut Context<Self>) {
        if error == NetError::Unauthorized {
            cx.emit(SignedOut { notice: Some(error.to_string()) });
        } else {
            window.push_notification((NotificationType::Error, SharedString::from(error.to_string())), cx);
        }
    }

    // ---- Sync connection ----

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (socket, mut events) = self.api.connect_socket();
        self.socket = Some(socket);
        self._socket_task = Some(cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events.next().await {
                let closed = matches!(event, SocketEvent::Closed);
                if this.update_in(cx, |this, window, cx| this.on_socket(event, window, cx)).is_err() {
                    return;
                }
                if closed {
                    break;
                }
            }
            // Try again shortly; the page tree and open page resynchronise on connect.
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update_in(cx, |this, window, cx| this.connect(window, cx));
        }));
    }

    /// A connection can end without a word: the phone was in the
    /// background, Wi-Fi gave way to mobile data. Edits sent into it would
    /// wait for the next reconnect, so the connection is checked when the
    /// window comes back and every half minute while it is in front.
    fn watch_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.check_connection(window, cx);
            }
        }));
        self._heartbeat = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(HEARTBEAT).await;
                let checked = this.update_in(cx, |this, window, cx| {
                    if window.is_window_active() {
                        this.check_connection(window, cx);
                    }
                });
                if checked.is_err() {
                    return;
                }
            }
        }));
    }

    /// Pings the server and connects again if no answer comes.
    fn check_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.connected {
            // Between two attempts: make the next one now.
            if self.socket.is_none() {
                self.connect(window, cx);
            }
            return;
        }
        let heard = self.heard;
        self.send(ClientMsg::Ping);
        self._ping_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PING_TIMEOUT).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.connected && this.heard == heard {
                    log::info!("sync: the server did not answer; connecting again");
                    // The page tree and the open page catch up on connect,
                    // and the open page sends what the server is missing.
                    this.connected = false;
                    this.connect(window, cx);
                    cx.notify();
                }
            });
        }));
    }

    /// After the connection is lost: signs out if the server no longer
    /// accepts the session (the account was deleted, say). Otherwise this
    /// would go unnoticed, with edits that are never saved. Any other
    /// failure is left to the reconnecting.
    fn check_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            if let Err(error @ NetError::Unauthorized) = api.get::<MeResponse>("/api/me").await {
                let _ = this.update_in(cx, |this, window, cx| this.fail(error, window, cx));
            }
        })
        .detach();
    }

    fn send(&self, msg: ClientMsg) {
        if let Some(socket) = &self.socket {
            socket.send(&msg);
        }
    }

    fn on_socket(&mut self, event: SocketEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.heard += 1;
        match event {
            SocketEvent::Opened => {
                let was_connected = std::mem::replace(&mut self.connected, true);
                self.forget_peers(cx);
                if let Some(org) = &self.org {
                    self.send(ClientMsg::WatchOrg { org: org.id.clone() });
                }
                if let Main::Page(view) = &self.main {
                    self.send(ClientMsg::Subscribe { page: view.read(cx).page.id.clone() });
                }
                if !was_connected {
                    if let Main::Page(view) = &self.main {
                        view.update(cx, |view, cx| view.reload_comments(window, cx));
                    }
                    // Anything announced while disconnected was missed.
                    crate::embeds::all_changed(cx);
                    self.reload_pages(window, cx);
                    self.reload_people(cx);
                    self.reload_inbox(cx);
                }
            }
            SocketEvent::Closed => {
                self.socket = None;
                self.forget_peers(cx);
                if std::mem::replace(&mut self.connected, false) {
                    self.check_session(window, cx);
                }
            }
            SocketEvent::Message(msg) => match msg {
                ServerMsg::Snapshot { page, data } => self.deliver(&page, &data, true, window, cx),
                ServerMsg::Update { page, data } => self.deliver(&page, &data, false, window, cx),
                ServerMsg::TreeChanged { org } => {
                    if self.org.as_ref().is_some_and(|current| current.id == org) {
                        self.reload_pages(window, cx);
                    }
                }
                ServerMsg::RelationsChanged { .. } => {
                    if let Main::Page(view) = &self.main {
                        view.update(cx, |view, cx| view.reload_relations(cx));
                    }
                }
                ServerMsg::Presence { page, viewers } => {
                    if let Main::Page(view) = &self.main {
                        let others: Vec<Viewer> = viewers.into_iter().filter(|viewer| viewer.id != self.me.id).collect();
                        view.update(cx, |view, cx| {
                            if view.page.id == page {
                                view.set_viewers(others, cx);
                            }
                        });
                    }
                }
                ServerMsg::TasksChanged { org } => {
                    if let Main::Tasks(view) = &self.main
                        && view.read(cx).org_id() == org
                    {
                        view.update(cx, |view, cx| view.reload(cx));
                    }
                }
                ServerMsg::PageChanged { page } => crate::embeds::changed(&page, cx),
                ServerMsg::InboxChanged => self.reload_inbox(cx),
                ServerMsg::CommentsChanged { page } => {
                    if let Main::Page(view) = &self.main {
                        view.update(cx, |view, cx| {
                            if view.page.id == page {
                                view.reload_comments(window, cx);
                            }
                        });
                    }
                }
                ServerMsg::Cursor { page, connection, viewer, at } => {
                    if let Main::Page(view) = &self.main {
                        view.update(cx, |view, cx| {
                            if view.page.id == page {
                                view.set_peer(connection, viewer, at, cx);
                            }
                        });
                    }
                }
                ServerMsg::Error { message } => log::warn!("sync: {message}"),
                ServerMsg::Pong => {}
            },
        }
        cx.notify();
    }

    /// Nobody's cursor is known without a connection, and a new one starts over.
    fn forget_peers(&mut self, cx: &mut Context<Self>) {
        if let Main::Page(view) = &self.main {
            view.update(cx, |view, cx| view.forget_peers(cx));
        }
    }

    fn deliver(&mut self, page: &str, data: &str, snapshot: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Main::Page(view) = &self.main else { return };
        let Some(bytes) = b64_decode(data) else { return };
        view.update(cx, |view, cx| {
            if view.page.id == page {
                view.apply_remote(&bytes, snapshot, window, cx);
                view.find_awaited(window, cx);
            }
        });
    }

    // ---- Organizations ----

    fn select_org(&mut self, org: Org, window: &mut Window, cx: &mut Context<Self>) {
        self.main_to_empty(cx);
        self.record(true, cx);
        self.enter_org(org, window, cx);
    }

    /// Makes `org` the current organization without leaving the screen that is open.
    fn enter_org(&mut self, org: Org, window: &mut Window, cx: &mut Context<Self>) {
        self.close_page(cx);
        net::save_setting(SETTING_ORG, Some(&org.id));
        self.send(ClientMsg::WatchOrg { org: org.id.clone() });
        self.org = Some(org);
        self.pages.clear();
        self.shared.clear();
        self.expanded.clear();
        self.reload_pages(window, cx);
        self.reload_people(cx);
    }

    /// Fetches who can be named in the organization.
    fn reload_people(&mut self, cx: &mut Context<Self>) {
        let Some(org) = self.org.clone().filter(|_| !self.api.is_local()) else { return };
        let api = self.api.clone();
        cx.spawn(async move |this, cx| {
            // An older server does not say: then nobody can be.
            let people = api.get::<Vec<Viewer>>(&format!("/api/orgs/{}/people", org.id)).await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                if this.org.as_ref().map(|o| &o.id) == Some(&org.id) {
                    crate::people::set(people, cx);
                }
            });
        })
        .detach();
    }

    // ---- The inbox ----

    fn reload_inbox(&mut self, cx: &mut Context<Self>) {
        if let Some((view, _)) = &self.inbox {
            view.update(cx, |view, cx| view.reload(cx));
        }
    }

    fn open_inbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((view, _)) = &self.inbox else { return };
        let view = view.clone();
        view.update(cx, |view, cx| view.reload(cx));
        window.open_dialog(cx, move |dialog, window, _| {
            dialog.title("Inbox").width(ui::dialog_width(520., window)).child(view.clone())
        });
    }

    /// Goes to what a notice is about, also in another organization.
    fn open_notice(&mut self, notice: &Notice, window: &mut Window, cx: &mut Context<Self>) {
        window.close_dialog(cx);
        let spot = match &notice.thread_id {
            Some(thread) => Spot::Thread(thread.clone()),
            None if notice.kind == NoticeKind::Task => Spot::TaskOf(self.me.id.clone()),
            None => Spot::Mention(self.me.id.clone()),
        };
        self.spot = Some((notice.page_id.clone(), spot));
        if self.pages.iter().any(|page| page.id == notice.page_id) {
            self.open_page(&notice.page_id, window, cx);
        } else {
            self.wanted = Some(Route::Page { id: notice.page_id.clone(), board: None });
            self.follow_wanted(window, cx);
        }
    }

    /// Hands the page now open the place to go to on it.
    fn go_to_spot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Main::Page(view) = &self.main else { return };
        let view = view.clone();
        if let Some((_, spot)) = self.spot.take_if(|(page, _)| *page == view.read(cx).page.id) {
            view.update(cx, |view, cx| view.go_to_spot(spot, window, cx));
            self.record(true, cx);
        }
    }

    /// Fetches the organizations again, e.g. after the administrator changed them.
    fn reload_orgs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let me = api.get::<MeResponse>("/api/me").await;
            let _ = this.update_in(cx, |this, window, cx| match me {
                Ok(me) => {
                    this.me = me.user;
                    this.orgs = me.orgs;
                    let current = this.org.as_ref().and_then(|org| this.orgs.iter().find(|o| o.id == org.id)).cloned();
                    match (current, this.orgs.first().cloned()) {
                        (Some(org), _) => this.org = Some(org),
                        // The current organization is gone (or there was none):
                        // fall back to the first one, staying on the open screen.
                        (None, Some(first)) => this.enter_org(first, window, cx),
                        (None, None) => {
                            this.org = None;
                            this.pages.clear();
                            this.close_page(cx);
                        }
                    }
                    cx.notify();
                }
                Err(error) => this.fail(error, window, cx),
            });
        })
        .detach();
    }

    // ---- Page tree ----

    fn reload_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(org) = self.org.clone() else { return };
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let pages = api.get::<Vec<PageMeta>>(&format!("/api/orgs/{}/pages", org.id)).await;
            let shared = api.get::<Vec<Id>>(&format!("/api/orgs/{}/shares", org.id)).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.org.as_ref().map(|o| &o.id) != Some(&org.id) {
                    return; // the user switched organizations meanwhile
                }
                match pages.and_then(|pages| Ok((pages, shared?))) {
                    Ok((pages, shared)) => {
                        this.shared = shared.into_iter().collect();
                        this.set_pages(pages, window, cx);
                    }
                    Err(error) => this.fail(error, window, cx),
                }
            });
        })
        .detach();
    }

    fn set_pages(&mut self, pages: Vec<PageMeta>, window: &mut Window, cx: &mut Context<Self>) {
        self.pages = pages;
        crate::embeds::set_pages(self.pages.clone(), cx);
        if let Main::Graph(view) = &self.main {
            let view = view.clone();
            if Some(view.read(cx).org_id()) == self.org.as_ref().map(|o| o.id.as_str()) {
                view.update(cx, |view, cx| view.reload(window, cx));
            } else {
                // Another organization: its own graph.
                self.show_graph(None, window, cx);
            }
        }
        if let Main::Tasks(view) = &self.main {
            if Some(view.read(cx).org_id()) == self.org.as_ref().map(|o| o.id.as_str()) {
                view.clone().update(cx, |view, cx| view.reload(cx));
            } else {
                self.show_tasks(window, cx);
            }
        }
        if let Main::Page(view) = &self.main {
            let open_id = view.read(cx).page.id.clone();
            match self.pages.iter().find(|p| p.id == open_id).cloned() {
                Some(meta) => {
                    let pages = self.pages.clone();
                    view.update(cx, |view, cx| view.set_tree(meta, &pages, window, cx));
                }
                // The open page was deleted, here or by someone else.
                None => {
                    self.close_page(cx);
                    self.record(false, cx);
                }
            }
        }
        self.follow_wanted(window, cx);
        cx.notify();
    }

    fn main_to_empty(&mut self, cx: &mut Context<Self>) {
        self.close_page(cx);
        self.main = Main::Empty;
        self._admin_events = None;
        self._graph_events = None;
        self._tasks_events = None;
    }

    /// Closes the open page, if any. The administration screen stays open.
    fn close_page(&mut self, cx: &mut Context<Self>) {
        if let Main::Page(view) = &self.main {
            self.send(ClientMsg::Unsubscribe { page: view.read(cx).page.id.clone() });
            self.main = Main::Empty;
            self._page_events = None;
        }
        cx.notify();
    }

    /// Opens a page because the user asked for it here.
    pub fn open_page(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let already_open = matches!(&self.main, Main::Page(view) if view.read(cx).page.id == id);
        if self.show_page(id, None, window, cx) && !already_open {
            self.record(true, cx);
        }
    }

    /// Shows a page of the current organization, on its whiteboard or its
    /// note, or else in the mode it opens in. Returns whether there is one.
    fn show_page(&mut self, id: &str, board: Option<bool>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mode_for = |whiteboard: bool| if board.unwrap_or(whiteboard) { Mode::Board } else { Mode::Page };
        if let Main::Page(view) = &self.main
            && view.read(cx).page.id == id
        {
            let mode = mode_for(view.read(cx).page.whiteboard);
            self.navigation_open = false;
            // Back and Forward also move between a page and its whiteboard.
            let view = view.clone();
            if view.read(cx).is_board() != (mode == Mode::Board) {
                view.update(cx, |view, cx| view.set_mode(mode, window, cx));
            }
            self.go_to_spot(window, cx);
            cx.notify();
            return true;
        }
        let Some(meta) = self.pages.iter().find(|p| p.id == id).cloned() else { return false };
        let mode = mode_for(meta.whiteboard);
        self.navigation_open = false;
        self.main_to_empty(cx);
        for ancestor in tree::ancestors(&self.pages, id) {
            self.expanded.insert(ancestor.id.clone());
        }
        let (api, pages) = (self.api.clone(), self.pages.clone());
        let me = self.me.id.clone();
        let view = cx.new(|cx| {
            let mut view = PageView::new(api, meta, &pages, mode, window, cx);
            view.follow_comments(me, window, cx);
            view
        });
        self._page_events = Some(cx.subscribe_in(&view, window, Self::on_page_event));
        self.send(ClientMsg::Subscribe { page: id.to_owned() });
        self.main = Main::Page(view);
        accounts::opened(&self.account, id);
        self.go_to_spot(window, cx);
        self.hits = None;
        cx.notify();
        true
    }

    fn on_page_event(&mut self, view: &Entity<PageView>, event: &PageEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            PageEvent::Outgoing(update) => {
                let page = view.read(cx).page.id.clone();
                self.send(ClientMsg::Update { page, data: b64_encode(update) });
            }
            PageEvent::Cursor(at) => {
                let page = view.read(cx).page.id.clone();
                self.send(ClientMsg::Cursor { page, at: at.clone() });
            }
            PageEvent::Open(id) => self.open_page(&id.clone(), window, cx),
            PageEvent::OpenTitle(title) => {
                let wanted = links::normalize_title(title);
                match self.pages.iter().find(|p| links::normalize_title(&p.title) == wanted).map(|p| p.id.clone()) {
                    Some(id) => self.open_page(&id, window, cx),
                    // A link to a page that does not exist yet creates it next to this one.
                    None => {
                        let parent = view.read(cx).page.parent_id.clone();
                        self.create_page(parent, Some(title.clone()), window, cx);
                    }
                }
            }
            PageEvent::ShowNavigation => {
                self.navigation_open = true;
                cx.notify();
            }
            PageEvent::ModeChanged => self.record(true, cx),
            PageEvent::ShowInGraph(id) => self.open_graph(Some(id.clone()), window, cx),
            PageEvent::Failed(error) => self.fail(error.clone(), window, cx),
        }
    }

    /// Asks which page `id` should become a sub-page of, and moves it there.
    fn choose_parent(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        // A page cannot go below itself or anything below it.
        let below = tree::subtree_ids(&self.pages, &id);
        let candidates: Vec<(Id, String)> =
            self.pages.iter().filter(|p| !below.contains(&p.id)).map(|p| (p.id.clone(), p.title.clone())).collect();
        let picker = cx.new(|cx| PagePicker::new(candidates, window, cx));
        let subscription = cx.subscribe_in(&picker, window, move |this, _, Picked(parent): &Picked, window, cx| {
            let request = MovePageRequest { parent_id: Some(parent.clone()), after_id: None, append: true };
            this.move_page(id.clone(), request, window, cx);
            this.picker = None;
            window.close_dialog(cx);
        });
        self.picker = Some((picker.clone(), subscription));
        window.open_dialog(cx, move |dialog, window, _| {
            dialog.title("Move under…").width(ui::dialog_width(480., window)).child(picker.clone())
        });
    }

    /// The actions for one page of the tree, for its right-click menu and
    /// for the menu button a touch screen gets instead.
    fn row_menu(
        menu: PopupMenu,
        view: &Entity<Self>,
        id: &Id,
        nested: bool,
        local: bool,
        window: &mut Window,
    ) -> PopupMenu {
        let item = |label: &'static str, id: &Id, act: fn(&mut Self, Id, &mut Window, &mut Context<Self>)| {
            let id = id.clone();
            PopupMenuItem::new(label)
                .on_click(window.listener_for(view, move |this, _, window, cx| act(this, id.clone(), window, cx)))
        };
        menu.item(item("New sub-page", id, |this, id, window, cx| this.create_page(Some(id), None, window, cx)))
            .item(item("Move under…", id, Self::choose_parent))
            .when(nested, |menu| {
                menu.item(item("Move to top level", id, |this, id, window, cx| {
                    let request = MovePageRequest { parent_id: None, after_id: None, append: true };
                    this.move_page(id, request, window, cx);
                }))
            })
            .when(!local, |menu| {
                menu.item(item("Share…", id, |this, id, window, cx| {
                    if let Some(page) = this.pages.iter().find(|p| p.id == id).cloned() {
                        crate::share::open_share_dialog(this.api.clone(), page, window, cx);
                    }
                }))
                .item(item("Import here…", id, |this, id, window, cx| {
                    if let (Some(org), Some(page)) = (this.org.clone(), this.pages.iter().find(|p| p.id == id).cloned()) {
                        this.expanded.insert(id);
                        crate::importer::import_into(this.api.clone(), org, Some(page), window, cx);
                    }
                }))
            })
            .separator()
            .item(item("Delete…", id, Self::confirm_delete))
    }

    fn create_page(&mut self, parent: Option<Id>, title: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(org) = self.org.clone() else { return };
        let api = self.api.clone();
        if let Some(parent) = &parent {
            self.expanded.insert(parent.clone());
        }
        cx.spawn_in(window, async move |this, cx| {
            let request = CreatePageRequest { parent_id: parent, title, markdown: None };
            let created = api.post::<PageMeta>(&format!("/api/orgs/{}/pages", org.id), &request).await;
            let _ = this.update_in(cx, |this, window, cx| match created {
                Ok(page) => {
                    let id = page.id.clone();
                    if !this.pages.iter().any(|p| p.id == id) {
                        this.pages.push(page);
                    }
                    this.open_page(&id, window, cx);
                    if let Main::Page(view) = &this.main {
                        view.update(cx, |view, cx| view.focus_title(window, cx));
                    }
                }
                Err(error) => this.fail(error, window, cx),
            });
        })
        .detach();
    }

    fn confirm_delete(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = self.pages.iter().find(|p| p.id == id) else { return };
        let below = tree::subtree_ids(&self.pages, &id).len() - 1;
        let title = page.title.clone();
        let detail = match below {
            0 => "It moves to the trash and can be restored from there.".to_owned(),
            1 => "Its sub-page moves to the trash with it. Both can be restored from there.".to_owned(),
            n => format!("Its {n} sub-pages move to the trash with it. All can be restored from there."),
        };
        let view = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, id) = (view.clone(), id.clone());
            alert
                .confirm()
                .title(format!("Delete “{title}”?"))
                .description(detail.clone())
                .ok_text("Delete")
                .on_ok(move |_, window, cx| {
                    view.update(cx, |this, cx| this.delete_page(id.clone(), window, cx));
                    true
                })
        });
    }

    fn delete_page(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.delete(&format!("/api/pages/{id}")).await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(()) => this.reload_pages(window, cx),
                Err(error) => this.fail(error, window, cx),
            });
        })
        .detach();
    }

    fn move_page(&mut self, id: Id, request: MovePageRequest, window: &mut Window, cx: &mut Context<Self>) {
        if request.parent_id.as_deref() == Some(id.as_str()) {
            return;
        }
        if let Some(parent) = &request.parent_id {
            self.expanded.insert(parent.clone());
        }
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.post::<PageMeta>(&format!("/api/pages/{id}/move"), &request).await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(_) => this.reload_pages(window, cx),
                Err(error) => this.fail(error, window, cx),
            });
        })
        .detach();
    }

    // ---- Quick switcher ----

    fn open_switcher(&mut self, _: &OpenSwitcher, window: &mut Window, cx: &mut Context<Self>) {
        let Some(org) = self.org.clone() else { return };
        // The page that is open is not one to go to.
        let open = match &self.main {
            Main::Page(view) => Some(view.read(cx).page.id.clone()),
            _ => None,
        };
        let recent = accounts::recent(&self.account).into_iter().filter(|id| open.as_ref() != Some(id)).collect();
        let (api, pages, entries) = (self.api.clone(), self.pages.clone(), self.switcher_entries(cx));
        let switcher = cx.new(|cx| Switcher::new(api, org.id, pages, recent, entries, window, cx));
        let subscription = cx.subscribe_in(&switcher, window, |this, _, chosen: &Chosen, window, cx| {
            this.switcher = None;
            window.close_dialog(cx);
            this.follow_choice(chosen.clone(), window, cx);
        });
        self.switcher = Some((switcher.clone(), subscription));
        // The builder can run again while the dialog is open; only the first
        // run may move focus.
        let focus_once = std::cell::Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if focus_once.replace(false) {
                switcher.read(cx).palette().clone().update(cx, |palette, cx| palette.focus(window, cx));
            }
            dialog.close_button(false).width(ui::dialog_width(600., window)).child(switcher.clone())
        });
    }

    /// The commands the switcher offers here.
    fn switcher_entries(&self, cx: &App) -> Vec<Entry> {
        use gpui_kit::assets::IconName as Lucide;
        let mut entries = Vec::new();
        let mut add = |act, label: SharedString, icon: Icon| entries.push(Entry { act, label, icon });
        add(Act::NewPage, "New page".into(), Icon::new(IconName::Plus));
        if let Main::Page(view) = &self.main {
            add(Act::NewSubPage, "New sub-page".into(), Icon::new(IconName::Plus));
            if view.read(cx).is_board() {
                add(Act::ShowNote, "Open the page's note".into(), Icon::new(IconName::FileText));
            } else {
                add(Act::ShowBoard, "Open the page's whiteboard".into(), Icon::new(Lucide::Workflow));
            }
        }
        add(Act::Tasks, "Tasks".into(), Icon::new(Lucide::ListTodo));
        add(Act::Graph, "Graph of pages".into(), Icon::new(Lucide::Waypoints));
        add(Act::Trash, "Trash".into(), Icon::new(Lucide::Trash));
        // Local notes have no administration, but their files.
        if self.api.is_local() {
            add(Act::Admin, "Files".into(), Icon::new(Lucide::HardDrive));
        } else if self.me.is_admin {
            add(Act::Admin, "Administration".into(), Icon::new(IconName::Settings));
        }
        for org in self.orgs.iter().filter(|org| self.org.as_ref().map(|open| &open.id) != Some(&org.id)) {
            add(Act::Org(org.clone()), format!("Organization: {}", org.name).into(), Icon::new(IconName::ChevronsUpDown));
        }
        if self.can_switch {
            for account in accounts::offered_here().into_iter().filter(|account| !account.same(&self.account)) {
                let label = format!("Account: {}", account.label()).into();
                add(Act::Account(account), label, Icon::new(IconName::CircleUser));
            }
        }
        for choice in theme::Choice::ALL.into_iter().filter(|choice| *choice != theme::choice()) {
            add(Act::Theme(choice), choice.label().into(), Icon::new(choice.icon()));
        }
        entries
    }

    fn follow_choice(&mut self, chosen: Chosen, window: &mut Window, cx: &mut Context<Self>) {
        let open = match &self.main {
            Main::Page(view) => Some(view.clone()),
            _ => None,
        };
        match chosen {
            Chosen::Open(id, query) => self.open_found(&id, query, window, cx),
            Chosen::Create(title) => self.create_page(None, Some(title), window, cx),
            Chosen::Run(act) => match act {
                Act::NewPage => self.create_page(None, None, window, cx),
                Act::NewSubPage => {
                    let parent = open.map(|view| view.read(cx).page.id.clone());
                    self.create_page(parent, None, window, cx);
                }
                Act::ShowBoard | Act::ShowNote => {
                    let mode = if matches!(act, Act::ShowBoard) { Mode::Board } else { Mode::Page };
                    if let Some(view) = open {
                        view.update(cx, |view, cx| view.set_mode(mode, window, cx));
                    }
                }
                Act::Tasks => self.open_tasks(window, cx),
                Act::Graph => self.open_graph(None, window, cx),
                Act::Trash => {
                    if let Some(org) = self.org.clone() {
                        crate::trash::open_trash_dialog(self.api.clone(), org, window, cx);
                    }
                }
                Act::Admin => self.open_admin(window, cx),
                Act::Org(org) => self.select_org(org, window, cx),
                Act::Account(account) => cx.emit(SwitchAccount { to: Some(account) }),
                Act::Theme(choice) => theme::choose(choice, window, cx),
            },
        }
    }

    // ---- Search ----

    /// Opens a page from a search: where it says what was searched for,
    /// unless its title already does.
    fn open_found(&mut self, id: &str, query: Option<Query>, window: &mut Window, cx: &mut Context<Self>) {
        let by_title = |query: &Query| self.pages.iter().any(|page| page.id == id && query.matches(&page.title));
        if let Some(query) = query.filter(|query| !by_title(query)) {
            self.spot = Some((id.to_owned(), Spot::Words(query)));
        }
        self.open_page(id, window, cx);
    }

    fn run_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_owned();
        let Some(org) = self.org.clone() else { return };
        if query.is_empty() {
            self.hits = None;
            self._search_task = None;
            cx.notify();
            return;
        }
        let api = self.api.clone();
        // Replacing the task cancels the previous, now outdated, search.
        self._search_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            let path = format!("/api/orgs/{}/search?q={}", org.id, crate::page::percent_encode(&query));
            let hits = api.get::<Vec<SearchHit>>(&path).await;
            let _ = this.update_in(cx, |this, window, cx| match hits {
                Ok(hits) => {
                    this.hits = Some(hits);
                    cx.notify();
                }
                Err(error) => this.fail(error, window, cx),
            });
        }));
    }

    // ---- Account ----

    /// Downloads the open organization as a zip of markdown files, an exact
    /// copy and its files. A browser tab cannot send the session's token,
    /// so the server first hands out a one-time address for the download.
    fn export_org(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(org) = self.org.clone() else { return };
        let api = self.api.clone();
        let base = api.base().to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let ticket = api.post::<BlobTicket>(&format!("/api/orgs/{}/export-ticket", org.id), &()).await;
            let _ = this.update_in(cx, |this, window, cx| match ticket {
                Ok(ticket) => {
                    cx.open_url(&format!("{base}{}", ticket.path));
                    window.push_notification(
                        (NotificationType::Info, "The download starts once the export is ready."),
                        cx,
                    );
                }
                Err(error) => this.fail(error, window, cx),
            });
        })
        .detach();
    }

    fn sign_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            // Best effort: the local session is dropped either way.
            let _ = api.post::<()>("/api/auth/logout", &()).await;
            let _ = this.update(cx, |_, cx| cx.emit(SignedOut { notice: None }));
        })
        .detach();
    }

    // ---- Google Drive ----

    /// Keeps the sync status shown up to date (it is in this process: asking
    /// costs nothing), and asks for changes when the window comes back.
    fn watch_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        self._sync_task = Some(cx.spawn(async move |this, cx| {
            loop {
                if let Ok(status) = api.get::<SyncStatus>("/api/sync").await {
                    let changed = this.update(cx, |this, cx| {
                        if this.sync.files != status.files {
                            crate::media::retry_failed(cx);
                        }
                        if this.sync != status {
                            this.sync = status;
                            cx.notify();
                        }
                    });
                    if changed.is_err() {
                        return;
                    }
                }
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        }));
        self._subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && this.sync.state != SyncState::Off {
                let api = this.api.clone();
                cx.spawn(async move |_, _| api.post::<()>("/api/sync/now", &()).await).detach();
            }
        }));
    }

    /// Signs in to Google again in the system browser, after Google stopped
    /// accepting the sign-in; sync picks up once it is done.
    fn sign_in_to_google(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[derive(serde::Deserialize)]
        struct Started {
            url: String,
        }
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let started = api.post::<Started>("/api/sync/sign-in", &()).await;
            let _ = this.update_in(cx, |this, window, cx| match started {
                // On Android Google shows its own screens: no address.
                Ok(started) if started.url.is_empty() => {}
                Ok(started) => net::navigate(&started.url, cx),
                Err(error) => this.fail(error, window, cx),
            });
        })
        .detach();
    }

    // ---- GitHub ----

    /// Starts linking a GitHub account: the browser client goes to GitHub
    /// and comes back here; the desktop app opens GitHub in the system
    /// browser and watches for the link to appear, for up to five minutes.
    fn link_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(target_family = "wasm")]
        let return_to = net::launch().client;
        #[cfg(not(target_family = "wasm"))]
        let return_to = None;
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let answer = api.post::<GithubLinkResponse>("/api/me/github/link", &GithubLinkRequest { return_to }).await;
            let _ = this.update_in(cx, |this, window, cx| match answer {
                Ok(link) => {
                    net::navigate(&link.url, cx);
                    if cfg!(not(target_family = "wasm")) {
                        this.watch_github_link(window, cx);
                    }
                }
                Err(error) => this.fail(error, window, cx),
            });
        })
        .detach();
    }

    fn watch_github_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        self._github_task = Some(cx.spawn_in(window, async move |this, cx| {
            for _ in 0..150 {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let Ok(me) = api.get::<MeResponse>("/api/me").await else { continue };
                if me.user.github_login.is_some() {
                    let _ = this.update_in(cx, |this, window, cx| {
                        let note = format!("Linked to GitHub as @{}.", me.user.github_login.as_deref().unwrap_or(""));
                        window.push_notification((NotificationType::Success, SharedString::from(note)), cx);
                        this.me = me.user;
                        this.refresh_admin(window, cx);
                        cx.notify();
                    });
                    break;
                }
            }
        }));
    }

    fn unlink_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        cx.spawn_in(window, async move |this, cx| {
            let answer = api.call_delete::<User>("/api/me/github").await;
            let _ = this.update_in(cx, |this, window, cx| match answer {
                Ok(user) => {
                    this.me = user;
                    this.refresh_admin(window, cx);
                    cx.notify();
                }
                Err(error) => this.fail(error, window, cx),
            });
        })
        .detach();
    }

    /// An open Administration screen lists the user too: keep it current.
    fn refresh_admin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Main::Admin(admin) = &self.main {
            admin.update(cx, |admin, cx| admin.reload(window, cx));
        }
    }

    fn open_admin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let already_open = matches!(self.main, Main::Admin(_));
        self.show_admin(window, cx);
        if !already_open {
            self.record(true, cx);
        }
    }

    fn show_admin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation_open = false;
        self.close_page(cx);
        let api = self.api.clone();
        let me = self.me.clone();
        let view = cx.new(|cx| AdminView::new(api, me, window, cx));
        self._admin_events = Some(cx.subscribe_in(&view, window, |this, _, event: &crate::admin::AdminEvent, window, cx| match event {
            crate::admin::AdminEvent::OrgsChanged => this.reload_orgs(window, cx),
            crate::admin::AdminEvent::ShowNavigation => {
                this.navigation_open = true;
                cx.notify();
            }
            crate::admin::AdminEvent::Failed(error) => this.fail(error.clone(), window, cx),
        }));
        self.main = Main::Admin(view);
        cx.notify();
    }

    // ---- The graph ----

    /// Shows the graph of the organization's pages, around `focus` if given.
    fn open_graph(&mut self, focus: Option<Id>, window: &mut Window, cx: &mut Context<Self>) {
        if let Main::Graph(view) = &self.main {
            self.navigation_open = false;
            if focus.is_some() {
                view.update(cx, |view, cx| view.set_focus(focus, cx));
            }
            cx.notify();
            return;
        }
        if self.show_graph(focus, window, cx) {
            self.record(true, cx);
        }
    }

    fn show_graph(&mut self, focus: Option<Id>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(org) = self.org.clone() else { return false };
        self.navigation_open = false;
        self.main_to_empty(cx);
        let view = cx.new(|cx| GraphView::new(self.api.clone(), org.id.clone(), focus, window, cx));
        self._graph_events = Some(cx.subscribe_in(&view, window, |this, _, event: &GraphEvent, window, cx| match event {
            GraphEvent::Open(id) => this.open_page(id, window, cx),
            GraphEvent::ShowNavigation => {
                this.navigation_open = true;
                cx.notify();
            }
            GraphEvent::Failed(error) => this.fail(error.clone(), window, cx),
        }));
        self.main = Main::Graph(view);
        cx.notify();
        true
    }

    /// Shows the list of tasks because the user asked for it here.
    fn open_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.main, Main::Tasks(_)) {
            self.navigation_open = false;
            cx.notify();
        } else if self.org.is_some() {
            self.show_tasks(window, cx);
            self.record(true, cx);
        }
    }

    fn show_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(org) = self.org.clone() else { return };
        self.navigation_open = false;
        self.main_to_empty(cx);
        let view = cx.new(|cx| TasksView::new(self.api.clone(), org.id, self.me.id.clone(), cx));
        self._tasks_events = Some(cx.subscribe_in(&view, window, |this, _, event: &TasksEvent, window, cx| match event {
            TasksEvent::Open(task) => {
                this.spot = Some((task.page.id.clone(), Spot::Task(task.clone())));
                this.open_page(&task.page.id, window, cx);
            }
            TasksEvent::ShowNavigation => {
                this.navigation_open = true;
                cx.notify();
            }
            TasksEvent::Failed(error) => this.fail(error.clone(), window, cx),
        }));
        self.main = Main::Tasks(view);
        cx.notify();
    }

    // ---- Rendering ----

    fn render_sidebar(&mut self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let org_name: SharedString =
            self.org.as_ref().map_or_else(|| "No organization".into(), |org| org.name.clone().into());
        let orgs = self.orgs.clone();
        let current = self.org.as_ref().map(|org| org.id.clone());
        let has_org = self.org.is_some();
        // Local notes have no server: no sharing, import or export.
        let local = self.api.is_local();

        // The organization: which one, and what can be done with all of it.
        // The person's own things are in the account menu at the bottom.
        let org_switcher = Button::new("org-switcher")
            .ghost()
            .label(org_name)
            .icon(IconName::ChevronsUpDown)
            .dropdown_menu({
                let view = view.clone();
                move |mut menu, window, _| {
                    for org in &orgs {
                        let open = current.as_ref() == Some(&org.id);
                        let org = org.clone();
                        menu = menu.item(PopupMenuItem::new(org.name.clone()).checked(open).on_click(
                            window.listener_for(&view, move |this, _, window, cx| this.select_org(org.clone(), window, cx)),
                        ));
                    }
                    if !has_org {
                        return menu;
                    }
                    if !orgs.is_empty() {
                        menu = menu.separator();
                    }
                    menu = menu.item(PopupMenuItem::new("Trash").on_click(window.listener_for(
                        &view,
                        |this, _, window, cx| {
                            if let Some(org) = this.org.clone() {
                                crate::trash::open_trash_dialog(this.api.clone(), org, window, cx);
                            }
                        },
                    )));
                    // Local notes have no administration, but their files.
                    if local {
                        return menu.item(PopupMenuItem::new("Files").on_click(
                            window.listener_for(&view, |this, _, window, cx| this.open_admin(window, cx)),
                        ));
                    }
                    menu.item(PopupMenuItem::new("Import…").on_click(window.listener_for(
                        &view,
                        |this, _, window, cx| {
                            if let Some(org) = this.org.clone() {
                                crate::importer::import_into(this.api.clone(), org, None, window, cx);
                            }
                        },
                    )))
                    .item(PopupMenuItem::new("Export as .zip").on_click(window.listener_for(
                        &view,
                        |this, _, window, cx| this.export_org(window, cx),
                    )))
                    .item(PopupMenuItem::new("Publish as documentation…").on_click(window.listener_for(
                        &view,
                        |this, _, window, cx| {
                            if let Some(org) = this.org.clone() {
                                crate::publish::open_publish_dialog(this.api.clone(), org, window, cx);
                            }
                        },
                    )))
                }
            });

        let list = if let Some(hits) = &self.hits {
            self.render_hits(hits, cx).into_any_element()
        } else {
            self.render_tree(compact, cx).into_any_element()
        };
        // On a narrow window the list covers what is open; this returns to it.
        let can_close = compact && !matches!(self.main, Main::Empty);

        v_flex()
            .h_full()
            .when(compact, |this| this.w_full())
            .when(!compact, |this| {
                this.w(px(SIDEBAR_WIDTH)).flex_shrink_0().border_r_1().border_color(cx.theme().sidebar_border)
            })
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            .child(
                h_flex()
                    .p_2()
                    .gap_1()
                    .justify_between()
                    .child(div().flex_1().min_w_0().child(org_switcher))
                    .when(self.org.is_some(), |this| {
                        this.child(
                            Button::new("open-graph")
                                .ghost()
                                .small()
                                .icon(gpui_kit::assets::IconName::Waypoints)
                                .selected(matches!(self.main, Main::Graph(_)))
                                .tooltip("Graph of pages")
                                .on_click(cx.listener(|this, _, window, cx| this.open_graph(None, window, cx))),
                        )
                        .child(
                            Button::new("new-page")
                                .ghost()
                                .small()
                                .icon(IconName::Plus)
                                .tooltip("New page")
                                .on_click(cx.listener(|this, _, window, cx| this.create_page(None, None, window, cx))),
                        )
                    })
                    .when(can_close, |this| {
                        this.child(Button::new("close-navigation").ghost().small().icon(IconName::Close).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.navigation_open = false;
                                cx.notify();
                            }),
                        ))
                    }),
            )
            .when(self.org.is_some(), |this| {
                this.child(div().px_2().pb_2().child(
                    Input::new(&self.search).small().cleanable(true).prefix(Icon::new(IconName::Search).small()),
                ))
                .child(
                    div().px_2().pb_2().child(
                        h_flex()
                            .id("open-tasks")
                            .px_2()
                            .py_1()
                            .gap_2()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .when(matches!(self.main, Main::Tasks(_)), |this| this.bg(cx.theme().sidebar_accent))
                            .hover(|style| style.bg(cx.theme().sidebar_accent))
                            .child(Icon::new(gpui_kit::assets::IconName::ListTodo).small().text_color(cx.theme().muted_foreground))
                            .child("Tasks")
                            .on_click(cx.listener(|this, _, window, cx| this.open_tasks(window, cx))),
                    ),
                )
            })
            .child(list)
            .child(self.render_status(cx))
            .child(self.render_account(cx))
    }

    /// The bottom row: who is signed in where, with the menu for switching
    /// accounts and for the person's own settings, and the theme.
    fn render_account(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let (name, place): (SharedString, Option<SharedString>) = match self.account.kind {
            // The user name, as the menu names accounts (display names repeat).
            accounts::Kind::Server => (self.account.name.clone().into(), Some(self.account.host().into())),
            accounts::Kind::Local => ("Local notes".into(), None),
            accounts::Kind::Drive => ("Google Drive".into(), Some(self.account.name.clone().into())),
        };
        let account = self.account.clone();
        let can_switch = self.can_switch;
        let is_admin = self.me.is_admin;
        let github = self.github;
        let github_login = self.me.github_login.clone();
        let local = self.api.is_local();
        let sign_out = match self.account.kind {
            accounts::Kind::Server => "Sign out",
            accounts::Kind::Local => "Close local notes",
            accounts::Kind::Drive => "Sign out of Google Drive",
        };
        let theme = theme::choice();

        let button = Button::new("account-menu")
            .ghost()
            .w_full()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::CircleUser).text_color(cx.theme().muted_foreground))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .child(div().w_full().truncate().text_sm().child(name))
                            .when_some(place, |this, place| {
                                this.child(
                                    div().w_full().truncate().text_xs().text_color(cx.theme().muted_foreground).child(place),
                                )
                            }),
                    )
                    .child(Icon::new(IconName::ChevronsUpDown).small().text_color(cx.theme().muted_foreground)),
            )
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |mut menu, window, _| {
                // The accounts on this device, read when the menu opens.
                if can_switch {
                    for other in accounts::offered_here() {
                        let open = other.same(&account);
                        menu = menu.item(PopupMenuItem::new(other.label()).checked(open).on_click(window.listener_for(
                            &view,
                            move |_, _, _, cx| {
                                if !open {
                                    cx.emit(SwitchAccount { to: Some(other.clone()) });
                                }
                            },
                        )));
                    }
                    menu = menu
                        .item(
                            PopupMenuItem::new("Add account…")
                                .on_click(window.listener_for(&view, |_, _, _, cx| cx.emit(SwitchAccount { to: None }))),
                        )
                        .separator();
                }
                menu.when(is_admin, |menu| {
                    menu.item(
                        PopupMenuItem::new("Administration")
                            .on_click(window.listener_for(&view, |this, _, window, cx| this.open_admin(window, cx))),
                    )
                })
                .when(!local, |menu| {
                    menu.item(PopupMenuItem::new("API tokens for agents").on_click(window.listener_for(
                        &view,
                        |this, _, window, cx| {
                            crate::admin::open_tokens_dialog(this.api.clone(), this.orgs.clone(), window, cx)
                        },
                    )))
                })
                .when(github, |menu| match &github_login {
                    None => menu.item(
                        PopupMenuItem::new("Link GitHub account")
                            .on_click(window.listener_for(&view, |this, _, window, cx| this.link_github(window, cx))),
                    ),
                    Some(login) => menu.item(
                        PopupMenuItem::new(format!("GitHub: @{login} · Unlink"))
                            .on_click(window.listener_for(&view, |this, _, window, cx| this.unlink_github(window, cx))),
                    ),
                })
                .when(!local, |menu| {
                    menu.item(PopupMenuItem::new("Change password").on_click(window.listener_for(
                        &view,
                        |this, _, window, cx| crate::admin::open_password_dialog(this.api.clone(), window, cx),
                    )))
                })
                .when(is_admin || !local, |menu| menu.separator())
                .item(
                    PopupMenuItem::new(sign_out)
                        .on_click(window.listener_for(&view, |this, _, window, cx| this.sign_out(window, cx))),
                )
            });

        h_flex()
            .px_1()
            .pb_1()
            .gap_1()
            .items_center()
            .child(div().flex_1().min_w_0().child(button))
            .children(self.render_bell(cx))
            .child(
                Button::new("theme")
                    .ghost()
                    .small()
                    .icon(theme.icon())
                    .tooltip(format!("{} (click for {})", theme.label(), theme.next().name()))
                    .on_click(move |_, window, cx| theme::choose(theme.next(), window, cx)),
            )
    }

    /// The bell beside the account, with how many notices are unread.
    fn render_bell(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let unread = self.inbox.as_ref()?.0.read(cx).unread()?;
        let count = crate::inbox::count_label(unread);
        Some(
            div()
                .relative()
                .child(
                    Button::new("inbox")
                        .ghost()
                        .small()
                        .icon(IconName::Bell)
                        .tooltip("Inbox")
                        .on_click(cx.listener(|this, _, window, cx| this.open_inbox(window, cx))),
                )
                .children(count.map(|count| {
                    div()
                        .absolute()
                        .top(px(-5.))
                        .right(px(-5.))
                        .h(px(15.))
                        .min_w(px(15.))
                        .px(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(cx.theme().primary)
                        .text_color(cx.theme().primary_foreground)
                        .text_size(px(10.))
                        .child(count)
                })),
        )
    }

    /// The line at the bottom of the sidebar: how the notes are kept in step.
    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (color, label): (Hsla, SharedString) = if !self.api.is_local() {
            if self.connected { (theme.success, "Synced".into()) } else { (theme.warning, "Reconnecting…".into()) }
        } else {
            match self.sync.state {
                SyncState::Off => (theme.success, format!("On {}", ui::THIS_DEVICE).into()),
                SyncState::Syncing => (theme.success, "Syncing…".into()),
                SyncState::Synced => (theme.success, "Synced".into()),
                SyncState::Offline => (theme.warning, "Offline · saved here".into()),
                SyncState::SignedOut => (theme.danger, "Not syncing".into()),
            }
        };
        let signed_out = self.api.is_local() && self.sync.state == SyncState::SignedOut;
        // Why it is offline, or what to do to sync again.
        let detail = self.sync.message.clone().filter(|_| matches!(self.sync.state, SyncState::Offline | SyncState::SignedOut));
        v_flex()
            .px_3()
            .py_2()
            .gap_1()
            .border_t_1()
            .border_color(theme.sidebar_border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().size_2().flex_shrink_0().rounded_full().bg(color))
                    .child(div().min_w_0().truncate().child(label))
                    .child(div().flex_1())
                    .when(signed_out, |this| {
                        this.child(
                            Button::new("google-sign-in")
                                .xsmall()
                                .outline()
                                .label("Sign in")
                                .on_click(cx.listener(|this, _, window, cx| this.sign_in_to_google(window, cx))),
                        )
                    })
            )
            .when_some(detail, |this, detail| this.child(div().child(detail)))
    }

    fn render_hits(&self, hits: &[SearchHit], cx: &mut Context<Self>) -> impl IntoElement {
        let query = Query::parse(&self.search.read(cx).value());
        let mut list = v_flex().id("search-hits").flex_1().min_h_0().px_2().gap_1().overflow_y_scrollbar();
        if hits.is_empty() {
            list = list.child(div().p_2().text_sm().text_color(cx.theme().muted_foreground).child("No pages match."));
        }
        for hit in hits {
            let id = hit.page.id.clone();
            list = list.child(
                v_flex()
                    .id(SharedString::from(format!("hit-{id}")))
                    .p_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().sidebar_accent))
                    .child(div().text_sm().font_medium().child(ui::marked(&hit.page.title, query.as_ref())))
                    .when(!hit.snippet.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .line_clamp(2)
                                .child(ui::marked(&hit.snippet, query.as_ref())),
                        )
                    })
                    .on_click(cx.listener({
                        let query = query.clone();
                        move |this, _, window, cx| this.open_found(&id, query.clone(), window, cx)
                    })),
            );
        }
        list
    }

    fn render_tree(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = match &self.main {
            Main::Page(view) => Some(view.read(cx).page.id.clone()),
            _ => None,
        };
        let rows = tree::flatten(&self.pages, |id| self.expanded.contains(id));
        let siblings = tree::children_map(&self.pages);
        let mut list = v_flex().id("page-tree").flex_1().min_h_0().px_2().overflow_y_scrollbar();

        if self.org.is_none() {
            let hint = if self.me.is_admin {
                "Create an organization under Administration to get started."
            } else {
                "You are not a member of any organization yet. Ask an administrator to add you."
            };
            return list.child(div().p_2().text_sm().text_color(cx.theme().muted_foreground).child(hint));
        }
        if rows.is_empty() {
            list = list.child(
                div().p_2().text_sm().text_color(cx.theme().muted_foreground).child("No pages yet. Create the first one with +."),
            );
        }
        for row in &rows {
            // The sibling this row follows, for dropping "just above this row".
            let previous = siblings
                .get(&row.page.parent_id.as_deref())
                .and_then(|group| {
                    let at = group.iter().position(|p| p.id == row.page.id)?;
                    at.checked_sub(1).map(|i| group[i].id.clone())
                });
            let selected = selected.as_deref() == Some(row.page.id.as_str());
            list = list.child(self.render_row(row, selected, previous, compact, cx));
        }
        // Dropping below the list moves a page to the end of the top level.
        list.child(
            div()
                .id("tree-end")
                .flex_1()
                .min_h(px(48.))
                .drag_over::<DraggedPage>(|style, _, _, cx| style.border_t_2().border_color(cx.theme().drag_border))
                .on_drop(cx.listener(|this, dragged: &DraggedPage, window, cx| {
                    let request = MovePageRequest { parent_id: None, after_id: None, append: true };
                    this.move_page(dragged.id.clone(), request, window, cx);
                })),
        )
    }

    fn render_row(
        &self,
        row: &TreeRow<'_>,
        selected: bool,
        previous: Option<Id>,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let nested = row.page.parent_id.is_some();
        let local = self.api.is_local();
        let is_shared = self.shared.contains(&row.page.id);
        let id = row.page.id.clone();
        let parent = row.page.parent_id.clone();
        let title: SharedString = row.page.title.clone().into();
        let expanded = self.expanded.contains(&id);
        let view = cx.entity();

        let toggle = if row.has_children {
            let id = id.clone();
            Button::new(SharedString::from(format!("toggle-{id}")))
                .ghost()
                .xsmall()
                .icon(if expanded { IconName::ChevronDown } else { IconName::ChevronRight })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if !this.expanded.remove(&id) {
                        this.expanded.insert(id.clone());
                    }
                    cx.notify();
                }))
                .into_any_element()
        } else {
            div().w(px(20.)).flex_shrink_0().into_any_element()
        };

        let item = h_flex()
            .id(SharedString::from(format!("page-{id}")))
            .group("page-row")
            // Taller where rows are pressed with a finger.
            .h(px(if compact { 40. } else { 30. }))
            .pl(px(4. + row.depth as f32 * 16.))
            .pr_1()
            .gap_1()
            .rounded_md()
            .text_sm()
            .cursor_pointer()
            .when(selected, |this| this.bg(cx.theme().sidebar_accent).font_medium())
            .hover(|style| style.bg(cx.theme().sidebar_accent))
            .child(toggle)
            .child(
                // Pages that open on their whiteboard show it.
                if row.page.whiteboard {
                    Icon::new(gpui_kit::assets::IconName::Workflow)
                } else {
                    Icon::new(IconName::FileText)
                }
                .small()
                .flex_shrink_0()
                .text_color(cx.theme().muted_foreground),
            )
            .child(div().flex_1().min_w_0().pl_1().truncate().child(title.clone()))
            .when(is_shared, |this| {
                this.child(
                    Icon::new(IconName::Globe).xsmall().flex_shrink_0().text_color(cx.theme().muted_foreground),
                )
            })
            // Hovering reveals the shortcut for a sub-page. A touch screen
            // has no hover and no right click, so there the whole menu sits
            // behind a button that is always shown.
            .when(!compact, |this| {
                this.child(div().invisible().group_hover("page-row", |style| style.visible()).child({
                    let id = id.clone();
                    Button::new(SharedString::from(format!("add-{id}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .tooltip("New sub-page")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.create_page(Some(id.clone()), None, window, cx);
                        }))
                }))
            })
            .when(compact, |this| {
                let (view, id) = (view.clone(), id.clone());
                this.child(
                    Button::new(SharedString::from(format!("menu-{id}")))
                        .ghost()
                        .small()
                        .icon(IconName::EllipsisVertical)
                        .dropdown_menu(move |menu, window, _| Self::row_menu(menu, &view, &id, nested, local, window)),
                )
            })
            .on_click(cx.listener({
                let id = id.clone();
                move |this, _, window, cx| this.open_page(&id, window, cx)
            }))
            .on_drag(DraggedPage { id: id.clone(), title }, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            // Dropping on a row makes the dragged page its last sub-page.
            .drag_over::<DraggedPage>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            .on_drop(cx.listener({
                let id = id.clone();
                move |this, dragged: &DraggedPage, window, cx| {
                    let request = MovePageRequest { parent_id: Some(id.clone()), after_id: None, append: true };
                    this.move_page(dragged.id.clone(), request, window, cx);
                }
            }))
            .context_menu({
                let id = id.clone();
                move |menu, window, _| Self::row_menu(menu, &view, &id, nested, local, window)
            });

        // A thin strip over the row's top edge: dropping there places the
        // dragged page as a sibling just above this row.
        let insert_above = div()
            .id(SharedString::from(format!("above-{id}")))
            .absolute()
            .top(px(-2.))
            .left_0()
            .right_0()
            .h(px(6.))
            .drag_over::<DraggedPage>(|style, _, _, cx| style.border_t_2().border_color(cx.theme().drag_border))
            .on_drop(cx.listener(move |this, dragged: &DraggedPage, window, cx| {
                if previous.as_deref() == Some(dragged.id.as_str()) {
                    return; // already directly above
                }
                let request = MovePageRequest { parent_id: parent.clone(), after_id: previous.clone(), append: false };
                this.move_page(dragged.id.clone(), request, window, cx);
            }));

        div().relative().child(item).child(insert_above)
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.focused(cx).is_none() {
            window.focus(&self.focus, cx);
        }
        let content = self.render_content(window, cx);
        div()
            .size_full()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::open_switcher))
            .child(content)
    }
}

impl Workspace {
    /// Back (Android's Back button, or Escape): on a narrow window, from what
    /// is open to the page list. Anywhere else the key goes on, and on Android
    /// Back then leaves the app as usual.
    fn go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        if ui::is_compact(window) && !self.navigation_open && !matches!(self.main, Main::Empty) {
            self.navigation_open = true;
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn render_content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let compact = ui::is_compact(window);
        let nothing_open = matches!(self.main, Main::Empty);
        if compact && (self.navigation_open || nothing_open) {
            // The page list is the whole screen until something is opened from it.
            return self.render_sidebar(true, cx).into_any_element();
        }
        let main = match &self.main {
            Main::Page(view) => view.clone().into_any_element(),
            Main::Admin(view) => view.clone().into_any_element(),
            Main::Graph(view) => view.clone().into_any_element(),
            Main::Tasks(view) => view.clone().into_any_element(),
            Main::Empty => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(IconName::FileText).size_8())
                .child(if self.org.is_some() { "Select a page, or create one with +." } else { "No organization selected." })
                .into_any_element(),
        };
        h_flex()
            .size_full()
            .when(!compact, |this| this.child(self.render_sidebar(false, cx)))
            .child(div().flex_1().min_w_0().h_full().child(main))
            .into_any_element()
    }
}
