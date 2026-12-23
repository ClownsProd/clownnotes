//! The quick switcher (Ctrl+K): the pages opened last, search by title and
//! text, and the workspace's commands, all from the keyboard.

use std::collections::HashSet;
use std::time::Duration;

use clown_core::search::{Candidate, Query, Search};
use clown_core::{Id, Org, PageMeta, SearchHit, tree};
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::accounts::Account;
use crate::net::Api;
use crate::{theme, ui};

const CONTEXT: &str = "Switcher";
/// How many of the last pages an empty box lists.
const RECENT_SHOWN: usize = 10;
/// How many pages a search lists.
const FOUND_SHOWN: usize = 30;
/// How long typing has to pause before the server is asked.
const PAUSE: Duration = Duration::from_millis(150);

actions!(switcher, [CreateTyped]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-enter", CreateTyped, Some(CONTEXT)),
        KeyBinding::new("cmd-enter", CreateTyped, Some(CONTEXT)),
    ]);
}

/// What can be done besides opening a page.
#[derive(Clone)]
pub enum Act {
    NewPage,
    NewSubPage,
    ShowBoard,
    ShowNote,
    Tasks,
    Graph,
    Trash,
    Admin,
    Org(Org),
    Account(Account),
    Theme(theme::Choice),
}

/// A line of the list that runs a command.
#[derive(Clone)]
pub struct Entry {
    pub act: Act,
    pub label: SharedString,
    pub icon: Icon,
}

/// What was chosen. The workspace closes the switcher and does it.
#[derive(Clone)]
pub enum Chosen {
    /// Opens a page, with what was searched for when that found it.
    Open(Id, Option<Query>),
    Create(String),
    Run(Act),
}

/// A page in the list.
#[derive(Clone)]
struct PageRow {
    id: Id,
    title: String,
    /// The titles of the pages above it.
    path: String,
    whiteboard: bool,
    snippet: String,
}

pub struct Switcher {
    api: Api,
    org: Id,
    pages: Vec<PageMeta>,
    /// The pages opened last, the latest first.
    recent: Vec<Id>,
    entries: Vec<Entry>,
    palette: Entity<CommandState>,
    typed: String,
    rows: Vec<PageRow>,
    /// Whether the server's answer is still to come.
    searching: bool,
    _search: Option<Task<()>>,
}

impl EventEmitter<Chosen> for Switcher {}

impl Switcher {
    pub fn new(
        api: Api,
        org: Id,
        pages: Vec<PageMeta>,
        recent: Vec<Id>,
        entries: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let palette = cx.new(|cx| CommandState::new(window, cx));
        let mut this = Self {
            api,
            org,
            pages,
            recent,
            entries,
            palette,
            typed: String::new(),
            rows: Vec::new(),
            searching: false,
            _search: None,
        };
        this.rows = this.recent_rows();
        this
    }

    /// The box and its list, for giving it the focus.
    pub fn palette(&self) -> &Entity<CommandState> {
        &self.palette
    }

    fn row(&self, id: &str, snippet: String) -> Option<PageRow> {
        let page = self.pages.iter().find(|page| page.id == id)?;
        let above: Vec<&str> = tree::ancestors(&self.pages, id).iter().map(|page| page.title.as_str()).collect();
        Some(PageRow {
            id: page.id.clone(),
            title: page.title.clone(),
            path: above.join(" / "),
            whiteboard: page.whiteboard,
            snippet,
        })
    }

    fn recent_rows(&self) -> Vec<PageRow> {
        // Those of other organizations and those that are gone are skipped.
        self.recent.iter().filter_map(|id| self.row(id, String::new())).take(RECENT_SHOWN).collect()
    }

    fn type_text(&mut self, typed: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.typed = typed.trim().to_owned();
        self._search = None;
        let query = if self.typed.starts_with('>') { None } else { Query::parse(&self.typed) };
        let Some(query) = query else {
            self.rows = if self.typed.is_empty() { self.recent_rows() } else { Vec::new() };
            self.set_searching(false, window, cx);
            return;
        };
        // Titles are here already; what the pages say comes from the server.
        let mut titles = Search::new(query, FOUND_SHOWN);
        for page in &self.pages {
            titles.offer(Candidate {
                id: &page.id,
                title: &page.title,
                updated_at: page.updated_at,
                text: "",
                cards: "",
            });
        }
        self.rows = titles.finish().iter().filter_map(|hit| self.row(&hit.page.id, String::new())).collect();
        self.set_searching(true, window, cx);
        let api = self.api.clone();
        let path = format!(
            "/api/orgs/{}/search?q={}&limit={FOUND_SHOWN}",
            self.org,
            crate::page::percent_encode(&self.typed)
        );
        // Replacing the task cancels the previous, now outdated, search.
        self._search = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PAUSE).await;
            let hits = api.get::<Vec<SearchHit>>(&path).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match hits {
                    Ok(hits) => this.add_found(hits),
                    // The titles still help without a connection.
                    Err(error) => log::warn!("search failed: {error}"),
                }
                this.set_searching(false, window, cx);
            });
        }));
    }

    fn set_searching(&mut self, searching: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.searching = searching;
        self.palette.update(cx, |palette, cx| palette.set_loading(searching, window, cx));
        cx.notify();
    }

    /// Adds the pages found by their text under those found by title, so
    /// that nothing moves under the person's hands.
    fn add_found(&mut self, hits: Vec<SearchHit>) {
        let listed: HashSet<Id> = self.rows.iter().map(|row| row.id.clone()).collect();
        let more: Vec<PageRow> = hits
            .into_iter()
            .filter(|hit| !listed.contains(&hit.page.id))
            .filter_map(|hit| self.row(&hit.page.id, hit.snippet))
            .collect();
        self.rows.extend(more);
        self.rows.truncate(FOUND_SHOWN);
    }

    /// The commands to list, with what each does.
    fn commands(&self) -> Vec<(Chosen, SharedString, Icon)> {
        let (only_commands, wanted) = match self.typed.strip_prefix('>') {
            Some(rest) => (true, rest.trim()),
            None => (false, self.typed.as_str()),
        };
        let query = Query::parse(wanted);
        let mut commands: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| query.as_ref().is_none_or(|query| query.matches(&entry.label)))
            .map(|entry| (Chosen::Run(entry.act.clone()), entry.label.clone(), entry.icon.clone()))
            .collect();
        // Last, and only once it is known what there is: Enter pressed early
        // must not make a page.
        if !only_commands && !wanted.is_empty() && !self.searching {
            commands.push((
                Chosen::Create(wanted.to_owned()),
                format!("New page “{wanted}”  (Ctrl+Enter)").into(),
                Icon::new(IconName::Plus),
            ));
        }
        commands
    }

    fn confirm(&mut self, at: IndexPath, cx: &mut Context<Self>) {
        let chosen = match at.section {
            0 => self.rows.get(at.row).map(|row| Chosen::Open(row.id.clone(), Query::parse(&self.typed))),
            _ => self.commands().into_iter().nth(at.row).map(|(chosen, ..)| chosen),
        };
        if let Some(chosen) = chosen {
            cx.emit(chosen);
        }
    }

    fn create_typed(&mut self, _: &CreateTyped, _: &mut Window, cx: &mut Context<Self>) {
        if !self.typed.is_empty() && !self.typed.starts_with('>') {
            cx.emit(Chosen::Create(self.typed.clone()));
        }
    }
}

fn render_page(row: &PageRow, query: Option<&Query>, cx: &App) -> impl IntoElement + use<> {
    let muted = cx.theme().muted_foreground;
    let icon = if row.whiteboard {
        Icon::new(gpui_kit::assets::IconName::Workflow)
    } else {
        Icon::new(IconName::FileText)
    };
    h_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .child(icon.small().flex_shrink_0().text_color(muted))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(div().min_w_0().truncate().child(ui::marked(&row.title, query)))
                        .when(!row.path.is_empty(), |this| {
                            this.child(
                                div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(row.path.clone()),
                            )
                        }),
                )
                .when(!row.snippet.is_empty(), |this| {
                    this.child(
                        div().w_full().truncate().text_xs().text_color(muted).child(ui::marked(&row.snippet, query)),
                    )
                }),
        )
}

impl Render for Switcher {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = Query::parse(&self.typed);
        let pages = self.rows.iter().cloned().map(|row| {
            let query = query.clone();
            CommandItem::new().child(move |_, cx| render_page(&row, query.as_ref(), cx))
        });
        let commands =
            self.commands().into_iter().map(|(_, label, icon)| CommandItem::new().label(label).icon(icon.small()));
        let heading = if self.typed.is_empty() { "Opened last" } else { "Pages" };
        // Both groups are always there, so a line's section tells its kind.
        let list = Command::new(&self.palette)
            .filterable(false)
            .bordered(false)
            .placeholder("Search pages, or type > for commands")
            .max_h(px(420.))
            .group(CommandGroup::new().label(heading).items(pages))
            .group(CommandGroup::new().label("Commands").items(commands))
            .on_query({
                let this = cx.weak_entity();
                move |typed, window, cx| {
                    let _ = this.update(cx, |this, cx| this.type_text(typed, window, cx));
                }
            })
            .on_confirm({
                let this = cx.weak_entity();
                move |at, _, cx| {
                    let _ = this.update(cx, |this, cx| this.confirm(at, cx));
                }
            });
        div().key_context(CONTEXT).on_action(cx.listener(Self::create_typed)).child(list)
    }
}
