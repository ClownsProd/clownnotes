//! A public link, opened without an account: the shared page and the pages
//! below it, or a whole organization published as documentation; read-only.
//!
//! Published documentation opens on an index of every page, and its list of
//! pages can be filtered by title.

use std::collections::HashSet;

use clown_core::tree::{self, TreeRow};
use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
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
    /// Narrows the list of pages of published documentation by title.
    filter: Entity<InputState>,
    _page_events: Option<Subscription>,
    _filter_events: Subscription,
}

impl SharedView {
    /// `route` is the [`Route::Share`] the client was opened with.
    pub fn new(api: Api, route: Route, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (token, page, board, server) = match route {
            Route::Share { token, page, board, server } => (token, page, board, server),
            _ => (String::new(), None, None, None),
        };
        crate::media::set_source(api.clone(), Some(token.clone()), cx);
        crate::embeds::set_source(api.clone(), Some(token.clone()), cx);
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter pages"));
        let _filter_events = cx.subscribe_in(&filter, window, |_, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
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
            filter,
            _page_events: None,
            _filter_events,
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
        match page {
            Some(id) => self.show(&id, board, window, cx),
            // Published documentation opens on its index.
            None if tree.whole_org => self.show_index(cx),
            None => {
                let id = tree.root_id.clone();
                self.show(&id, board, window, cx);
            }
        }
    }

    /// Closes the open page to show the index of published documentation.
    fn show_index(&mut self, cx: &mut Context<Self>) {
        self.page = None;
        self._page_events = None;
        self.navigation_open = false;
        cx.notify();
    }

    /// Puts the open page into the address.
    fn record(&self, push: bool, cx: &App) {
        let whole_org = self.tree.as_ref().is_some_and(|tree| tree.whole_org);
        let Some(view) = &self.page else {
            if whole_org {
                let route = Route::Share { token: self.token.clone(), page: None, board: None, server: self.server.clone() };
                net::set_route(&route, push);
            }
            return;
        };
        let view = view.read(cx);
        // The link's own page needs no id in the address; documentation
        // without one opens on its index instead.
        let is_root = !whole_org && self.tree.as_ref().is_some_and(|tree| tree.root_id == view.page.id);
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
                        let asked = this.wanted.take().or(open);
                        let target = asked.clone().filter(|(id, _)| tree.pages.iter().any(|p| &p.id == id));
                        // Documentation without a page asked for (or one
                        // that is gone) opens on its index.
                        let index = tree.whole_org && target.is_none();
                        let (target, board) = target.unwrap_or((tree.root_id.clone(), None));
                        this.expanded.insert(tree.root_id.clone());
                        // Embeds of pages outside the link show no more than their names.
                        crate::embeds::set_pages(tree.pages.clone(), cx);
                        this.tree = Some(tree);
                        this.error = None;
                        this.page = None;
                        if index {
                            this.show_index(cx);
                        } else {
                            this.show(&target, board, window, cx);
                        }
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
            PageEvent::Outgoing(_) | PageEvent::Cursor(_) => {}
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
        let query = self.filter.read(cx).value().trim().to_lowercase();
        if tree.whole_org {
            list = list.child(
                h_flex()
                    .id("shared-index")
                    .h(px(if compact { 40. } else { 30. }))
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(self.page.is_none() && !compact, |this| this.bg(cx.theme().sidebar_accent).font_medium())
                    .hover(|style| style.bg(cx.theme().sidebar_accent))
                    .child(Icon::new(gpui_kit::assets::IconName::BookOpen).small().text_color(cx.theme().muted_foreground))
                    .child("All pages")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_index(cx);
                        this.record(true, cx);
                    })),
            );
        }
        if query.is_empty() {
            for row in &tree::flatten(&tree.pages, |id| self.expanded.contains(id)) {
                list = list.child(self.render_row(row, selected.as_deref() == Some(row.page.id.as_str()), compact, cx));
            }
        } else {
            // A filtered list is flat: every page whose title matches.
            let rows = tree::flatten(&tree.pages, |_| true);
            let mut any = false;
            for row in rows.iter().filter(|row| row.page.title.to_lowercase().contains(&query)) {
                let flat = TreeRow { page: row.page, depth: 0, has_children: false };
                list = list.child(self.render_row(&flat, selected.as_deref() == Some(row.page.id.as_str()), compact, cx));
                any = true;
            }
            if !any {
                list = list.child(div().px_2().py_1().text_sm().text_color(cx.theme().muted_foreground).child("No page matches."));
            }
        }
        let heading: SharedString = tree.title.clone().map_or_else(|| "Shared pages".into(), Into::into);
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
                    .child(div().flex_1().min_w_0().truncate().text_sm().font_semibold().child(heading))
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
            .when(tree.whole_org, |this| {
                this.child(div().px_2().pb_2().flex_shrink_0().child(
                    Input::new(&self.filter).small().cleanable(true).prefix(Icon::new(IconName::Search).small()),
                ))
            })
            .child(list)
            .child(
                div()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().sidebar_border)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(if tree.whole_org { "Published documentation · ClownNotes" } else { "Read-only link · ClownNotes" }),
            )
    }

    /// Every page of published documentation as an indented list: what it
    /// opens on, and where "All pages" leads.
    fn render_index(&self, tree: &SharedTree, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let rows = tree::flatten(&tree.pages, |_| true);
        let mut list = v_flex().gap_0p5();
        for row in &rows {
            let id = row.page.id.clone();
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("index-{id}")))
                    .pl(px(8. + row.depth as f32 * 20.))
                    .pr_2()
                    .py_1()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().accent))
                    .child(
                        if row.page.whiteboard {
                            Icon::new(gpui_kit::assets::IconName::Workflow)
                        } else {
                            Icon::new(IconName::FileText)
                        }
                        .small()
                        .flex_shrink_0()
                        .text_color(muted),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .when(row.depth == 0, |this| this.font_medium())
                            .text_color(cx.theme().link)
                            .child(row.page.title.clone()),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.open(&id, window, cx))),
            );
        }
        let count = match rows.len() {
            0 => "Nothing has been written here yet.".to_owned(),
            1 => "1 page".to_owned(),
            n => format!("{n} pages"),
        };
        div().id("shared-index-page").flex_1().min_w_0().h_full().overflow_y_scroll().child(
            v_flex()
                .w_full()
                .max_w(px(760.))
                .mx_auto()
                .px_8()
                .py_10()
                .gap_4()
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_3xl().font_semibold().child(tree.title.clone().unwrap_or_default()))
                        .child(div().text_sm().text_color(muted).child(count)),
                )
                .child(list),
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
        let page = match self.page.clone() {
            Some(view) => Some(div().flex_1().min_w_0().h_full().child(view).into_any_element()),
            // On a narrow window the list of pages is the index.
            None if tree.whole_org && !compact => Some(self.render_index(tree, cx).into_any_element()),
            None => None,
        };
        // A link to a single page needs no list of pages beside it.
        let single = tree.pages.len() == 1 && !tree.whole_org;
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
