//! A public link, opened without an account: the shared page and the pages
//! below it, read-only.

use std::collections::HashSet;

use clown_core::tree::{self, TreeRow};
use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::net::{self, Api, Route};
use crate::page::{Mode, PageEvent, PageView};
use crate::ui;

pub struct SharedView {
    api: Api,
    token: String,
    /// The server named in the link, kept in the address as pages are opened.
    server: Option<String>,
    /// The page and view the address asked for, until the pages have arrived.
    wanted: Option<(Id, Option<bool>)>,
    /// The pages of the link; `None` until they have arrived.
    tree: Option<SharedTree>,
    /// Why the link could not be opened.
    error: Option<SharedString>,
    expanded: HashSet<Id>,
    page: Option<Entity<PageView>>,
    /// On a narrow window: whether the page list is shown instead of the page.
    navigation_open: bool,
    _page_events: Option<Subscription>,
}

impl SharedView {
    /// `route` is the [`Route::Share`] the client was opened with.
    pub fn new(api: Api, route: Route, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (token, page, board, server) = match route {
            Route::Share { token, page, board, server } => (token, page, board, server),
            _ => (String::new(), None, None, None),
        };
        crate::media::set_source(api.clone(), Some(token.clone()), cx);
        let mut this = Self {
            api,
            token,
            server,
            // Without a page, the address means the link's first page.
            wanted: Some((page.unwrap_or_default(), board)),
            tree: None,
            error: None,
            expanded: HashSet::new(),
            page: None,
            navigation_open: false,
            _page_events: None,
        };
        this.reload(window, cx);
        this
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Goes where the browser's address now points, within this link.
    pub fn go_to(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        let Route::Share { page, board, .. } = route else { return };
        let Some(tree) = &self.tree else {
            self.wanted = Some((page.unwrap_or_default(), board));
            return;
        };
        let id = page.unwrap_or_else(|| tree.root_id.clone());
        self.show(&id, board, window, cx);
    }

    /// Puts the open page into the address.
    fn record(&self, push: bool, cx: &App) {
        let Some(view) = &self.page else { return };
        let view = view.read(cx);
        let is_root = self.tree.as_ref().is_some_and(|tree| tree.root_id == view.page.id);
        let route = Route::Share {
            token: self.token.clone(),
            page: (!is_root).then(|| view.page.id.clone()),
            board: (view.is_board() != view.page.whiteboard).then_some(view.is_board()),
            server: self.server.clone(),
        };
        net::set_route(&route, push);
    }

    /// Fetches the link's pages; what is shared can change while it is open.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.api.base().is_empty() {
            self.error = Some("This link does not say which server it belongs to.".into());
            return;
        }
        let api = self.api.clone();
        let path = format!("/api/public/{}", self.token);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.get::<SharedTree>(&path).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match outcome {
                    Ok(tree) => {
                        // Keep the reader where they are if that page is still shared.
                        let open =
                            this.page.as_ref().map(|view| (view.read(cx).page.id.clone(), Some(view.read(cx).is_board())));
                        let (target, board) = this
                            .wanted
                            .take()
                            .or(open)
                            .filter(|(id, _)| tree.pages.iter().any(|p| &p.id == id))
                            .unwrap_or((tree.root_id.clone(), None));
                        this.expanded.insert(tree.root_id.clone());
                        this.tree = Some(tree);
                        this.error = None;
                        this.page = None;
                        this.show(&target, board, window, cx);
                        this.record(false, cx);
                    }
                    Err(_) if this.tree.is_none() => {
                        this.error = Some("This link does not work. It may have been switched off.".into());
                    }
                    Err(error) => {
                        window.push_notification((NotificationType::Error, SharedString::from(error.to_string())), cx)
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a page because the reader asked for it here.
    fn open(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let already_open = self.page.as_ref().is_some_and(|view| view.read(cx).page.id == id);
        // Following a card on a whiteboard keeps showing whiteboards.
        let board = self.page.as_ref().is_some_and(|view| view.read(cx).is_board()).then_some(true);
        self.show(id, board, window, cx);
        if !already_open {
            self.record(true, cx);
        }
    }

    /// Shows a page on its whiteboard or its note, or else in the mode it opens in.
    fn show(&mut self, id: &str, board: Option<bool>, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation_open = false;
        cx.notify();
        let Some(tree) = &self.tree else { return };
        if let Some(view) = self.page.clone().filter(|view| view.read(cx).page.id == id) {
            let board = board.unwrap_or(view.read(cx).page.whiteboard);
            if view.read(cx).is_board() != board {
                let mode = if board { Mode::Board } else { Mode::Page };
                view.update(cx, |view, cx| view.set_mode(mode, window, cx));
            }
            return;
        }
        let Some(meta) = tree.pages.iter().find(|p| p.id == id).cloned() else { return };
        let board = board.unwrap_or(meta.whiteboard);
        for ancestor in tree::ancestors(&tree.pages, id) {
            self.expanded.insert(ancestor.id.clone());
        }
        let (api, token, pages) = (self.api.clone(), self.token.clone(), tree.pages.clone());
        let view = cx.new(|cx| PageView::new_shared(api, token, meta, &pages, board, window, cx));
        self._page_events = Some(cx.subscribe_in(&view, window, Self::on_page_event));
        self.page = Some(view);
    }

    fn on_page_event(&mut self, _: &Entity<PageView>, event: &PageEvent, window: &mut Window, cx: &mut Context<Self>) {
        let outside = |window: &mut Window, cx: &mut Context<Self>| {
            window.push_notification((NotificationType::Info, "That page is not part of this shared link."), cx);
        };
        match event {
            PageEvent::Open(id) => match self.tree.as_ref().is_some_and(|tree| tree.pages.iter().any(|p| &p.id == id)) {
                true => self.open(&id.clone(), window, cx),
                false => outside(window, cx),
            },
            PageEvent::OpenTitle(title) => {
                let wanted = links::normalize_title(title);
                let found = self.tree.as_ref().and_then(|tree| {
                    tree.pages.iter().find(|p| links::normalize_title(&p.title) == wanted).map(|p| p.id.clone())
                });
                match found {
                    Some(id) => self.open(&id, window, cx),
                    None => outside(window, cx),
                }
            }
            PageEvent::ShowNavigation => {
                self.navigation_open = true;
                cx.notify();
            }
            PageEvent::Failed(error) => {
                window.push_notification((NotificationType::Error, SharedString::from(error.to_string())), cx)
            }
            PageEvent::ModeChanged => self.record(true, cx),
            PageEvent::ShowInGraph(_) => {}
            // A reader changes nothing, so there is nothing to send.
            PageEvent::Outgoing(_) => {}
        }
    }

    fn render_row(&self, row: &TreeRow<'_>, selected: bool, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let id = row.page.id.clone();
        let expanded = self.expanded.contains(&id);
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
        h_flex()
            .id(SharedString::from(format!("page-{id}")))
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
                if row.page.whiteboard {
                    Icon::new(gpui_kit::assets::IconName::Workflow)
                } else {
                    Icon::new(IconName::FileText)
                }
                .small()
                .flex_shrink_0()
                .text_color(cx.theme().muted_foreground),
            )
            .child(div().flex_1().min_w_0().pl_1().truncate().child(row.page.title.clone()))
            .on_click(cx.listener(move |this, _, window, cx| this.open(&id, window, cx)))
    }

    fn render_sidebar(&self, tree: &SharedTree, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.page.as_ref().map(|view| view.read(cx).page.id.clone());
        let mut list = v_flex().id("shared-tree").flex_1().min_h_0().px_2().overflow_y_scrollbar();
        for row in &tree::flatten(&tree.pages, |id| self.expanded.contains(id)) {
            list = list.child(self.render_row(row, selected.as_deref() == Some(row.page.id.as_str()), compact, cx));
        }
        v_flex()
            .h_full()
            .when(compact, |this| this.w_full())
            .when(!compact, |this| this.w(px(272.)).flex_shrink_0().border_r_1().border_color(cx.theme().sidebar_border))
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            .child(
                h_flex()
                    .h(px(44.))
                    .px_3()
                    .gap_1()
                    .flex_shrink_0()
                    .child(div().flex_1().min_w_0().truncate().text_sm().font_semibold().child("Shared pages"))
                    .child(
                        Button::new("shared-reload")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .tooltip("Load the latest version")
                            .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
                    )
                    .when(compact && self.page.is_some(), |this| {
                        this.child(Button::new("shared-close-nav").ghost().small().icon(IconName::Close).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.navigation_open = false;
                                cx.notify();
                            }),
                        ))
                    }),
            )
            .child(list)
            .child(
                div()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().sidebar_border)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Read-only link · ClownNotes"),
            )
    }
}

impl Render for SharedView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(tree) = &self.tree else {
            let text = self.error.clone().unwrap_or_else(|| "Opening the shared page…".into());
            return v_flex()
                .size_full()
                .p_6()
                .items_center()
                .justify_center()
                .text_center()
                .text_color(cx.theme().muted_foreground)
                .child(text)
                .into_any_element();
        };
        let compact = ui::is_compact(window);
        let page = self.page.clone().map(|view| div().flex_1().min_w_0().h_full().child(view));
        // A link to a single page needs no list of pages beside it.
        let single = tree.pages.len() == 1;
        if compact {
            return match page {
                Some(page) if !self.navigation_open => h_flex().size_full().child(page).into_any_element(),
                _ => self.render_sidebar(tree, true, cx).into_any_element(),
            };
        }
        h_flex()
            .size_full()
            .when(!single, |this| this.child(self.render_sidebar(tree, false, cx)))
            .children(page)
            .into_any_element()
    }
}
