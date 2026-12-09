//! One open page: its title, its note and its whiteboard.
//!
//! The note is markdown. In page mode it is shown formatted, block by block;
//! clicking a block turns that block into an editor for its markdown, and
//! leaving it shows it formatted again. Source mode edits the whole text.

use std::collections::HashMap;
use std::ops::Range;

use clown_core::doc::VersionVector;
use clown_core::links::{LinkTarget, PAGE_SCHEME, parse_links};
use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    Backspace, Editor, EditorState, Enter, Escape, Input, InputEvent, InputState, MoveDown, MoveUp, Textarea,
    TextareaState,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::blocks;
use crate::board::BoardUi;
use crate::net::{self, Api, NetError};
use crate::ui;

/// From this window width on, the relations panel is shown beside the note
/// unless it was closed.
const RELATIONS_BESIDE_FROM: f32 = 1100.;

/// The widest a note is laid out; wider windows get margins instead.
const COLUMN_WIDTH: f32 = 780.;

/// Scheme used in rendered notes for `[[Title]]` links.
const WIKI_SCHEME: &str = "wiki:";

/// The title the server gives a page that has none.
const UNTITLED: &str = "Untitled";

/// What the title field holds for a page: nothing for an untitled one, so
/// that typing a name does not have to delete a placeholder first.
fn shown_title(title: &str) -> String {
    if title == UNTITLED { String::new() } else { title.to_owned() }
}

pub enum PageEvent {
    /// A document update to send to the server.
    Outgoing(Vec<u8>),
    /// Open another page by id.
    Open(Id),
    /// Open the page with this title, creating it if there is none.
    OpenTitle(String),
    /// Show the page list; on a narrow window it is not beside the page.
    ShowNavigation,
    /// The page was switched between note and whiteboard.
    ModeChanged,
    Failed(NetError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The note, formatted; blocks are edited in place.
    Page,
    /// The note as one markdown text.
    Source,
    Board,
}

/// Keys the page gives a meaning of its own while a block is being edited.
#[derive(Clone, Copy)]
enum BlockKey {
    Up,
    Down,
    Backspace,
    Enter,
    Escape,
}

/// The part of the note that is open in the block editor, as a byte range of
/// the document's text.
struct BlockEdit {
    start: usize,
    end: usize,
}

pub struct PageView {
    pub(crate) api: Api,
    pub page: PageMeta,
    pub(crate) doc: PageDoc,
    /// The document version the server is known to have.
    sent: VersionVector,
    /// Whether the document has arrived from the server yet.
    pub(crate) loaded: bool,
    pub(crate) titles: HashMap<Id, String>,
    title: Entity<InputState>,
    /// The title of a rename that is under way.
    renaming_to: Option<String>,
    /// The whole note, for source mode.
    editor: Entity<EditorState>,
    /// The one block being edited in page mode.
    block_editor: Entity<TextareaState>,
    block: Option<BlockEdit>,
    /// The note or page body being edited on the whiteboard.
    pub(crate) note_editor: Entity<TextareaState>,
    mode: Mode,
    relations: PageRelations,
    pub(crate) board: BoardUi,
    /// The public link this page is read through, if any. Such a page
    /// cannot be changed and does not follow live edits.
    shared: Option<String>,
    /// Other people who have the page open right now.
    viewers: Vec<Viewer>,
    /// Whether the relations panel is shown; `None` follows the window width.
    show_relations: Option<bool>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PageEvent> for PageView {}

impl PageView {
    pub fn new(
        api: Api,
        page: PageMeta,
        pages: &[PageMeta],
        mode: Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(api, page, pages, mode, None, window, cx);
        this.reload_relations(cx);
        this
    }

    /// A page seen through a public link.
    pub fn new_shared(
        api: Api,
        token: String,
        page: PageMeta,
        pages: &[PageMeta],
        board: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mode = if board { Mode::Board } else { Mode::Page };
        let mut this = Self::build(api, page, pages, mode, Some(token), window, cx);
        this.load_shared(window, cx);
        this
    }

    fn build(
        api: Api,
        page: PageMeta,
        pages: &[PageMeta],
        mode: Mode,
        shared: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let title =
            cx.new(|cx| InputState::new(window, cx).placeholder(UNTITLED).default_value(shown_title(&page.title)));
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("markdown")
                .line_number(false)
                .folding(false)
                .soft_wrap(true)
                .placeholder("Markdown. Link to another page with [[Its title]].")
        });
        let block_editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 2000)
                .soft_wrap(true)
                .placeholder("Markdown: # heading, - list, **bold**, [[Page title]]")
        });
        let note_editor =
            cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 2000).soft_wrap(true).placeholder("Write here…"));
        let _subscriptions = vec![
            cx.subscribe_in(&title, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Blur => this.commit_title(window, cx),
                InputEvent::PressEnter { .. } => {
                    this.commit_title(window, cx);
                    this.edit_first_block(window, cx);
                }
                _ => {}
            }),
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) && this.mode == Mode::Source {
                    let text = this.editor.read(cx).value();
                    this.set_body(&text, cx);
                }
            }),
            cx.subscribe_in(&block_editor, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.on_block_edit(window, cx),
                InputEvent::Blur => {
                    // Focus may be moving to the same editor on another block.
                    if !this.block_editor.read(cx).focus_handle(cx).is_focused(window) {
                        this.end_block_edit(cx);
                    }
                }
                _ => {}
            }),
            cx.subscribe_in(&note_editor, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.on_note_edit(cx),
                InputEvent::Blur => {
                    if !this.note_editor.read(cx).focus_handle(cx).is_focused(window) {
                        this.stop_note_edit(cx);
                    }
                }
                _ => {}
            }),
        ];
        let doc = PageDoc::new();
        Self {
            api,
            sent: doc.version(),
            doc,
            loaded: false,
            titles: pages.iter().map(|p| (p.id.clone(), p.title.clone())).collect(),
            page,
            title,
            renaming_to: None,
            editor,
            block_editor,
            block: None,
            note_editor,
            mode,
            relations: PageRelations::default(),
            board: BoardUi::new(ui::is_compact(window), cx.focus_handle()),
            shared,
            viewers: Vec::new(),
            show_relations: None,
            _subscriptions,
        }
    }

    pub fn is_board(&self) -> bool {
        self.mode == Mode::Board
    }

    /// Whether the page is shown through a public link and cannot be changed.
    pub(crate) fn read_only(&self) -> bool {
        self.shared.is_some()
    }

    pub fn set_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        let board_changed = (self.mode == Mode::Board) != (mode == Mode::Board);
        self.end_block_edit(cx);
        self.stop_note_edit(cx);
        self.mode = mode;
        if mode == Mode::Source {
            let text = self.doc.text();
            self.editor.update(cx, |state, cx| state.set_value(text, window, cx));
        }
        if board_changed {
            cx.emit(PageEvent::ModeChanged);
        }
        cx.notify();
    }

    /// Sets who else has the page open.
    pub fn set_viewers(&mut self, viewers: Vec<Viewer>, cx: &mut Context<Self>) {
        if self.viewers != viewers {
            self.viewers = viewers;
            cx.notify();
        }
    }

    /// Puts the caret in the title, ready for naming a new page.
    pub fn focus_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_mode(Mode::Page, window, cx);
        self.title.update(cx, |state, cx| state.focus(window, cx));
    }

    /// Called when the page tree was refetched: this page may have been
    /// renamed or moved, and other titles may have changed.
    pub fn set_tree(&mut self, page: PageMeta, pages: &[PageMeta], window: &mut Window, cx: &mut Context<Self>) {
        self.titles = pages.iter().map(|p| (p.id.clone(), p.title.clone())).collect();
        let renamed = page.title != self.page.title;
        let moved = page.parent_id != self.page.parent_id;
        self.page = page;
        let editing_title = self.title.read(cx).focus_handle(cx).is_focused(window);
        if renamed && !editing_title {
            let title = shown_title(&self.page.title);
            self.title.update(cx, |state, cx| state.set_value(title, window, cx));
        }
        if renamed || moved {
            self.reload_relations(cx);
        }
        cx.notify();
    }

    // ---- Title ----

    fn commit_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() {
            return;
        }
        let title = self.title.read(cx).value().trim().to_owned();
        // Enter and the loss of focus that follows both end up here, so the
        // same title can be committed twice in a row.
        if title == shown_title(&self.page.title) || self.renaming_to.as_ref() == Some(&title) {
            return;
        }
        self.renaming_to = Some(title.clone());
        let api = self.api.clone();
        let id = self.page.id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let request = UpdatePageRequest { title: Some(title), icon: None };
            let outcome = api.patch::<PageMeta>(&format!("/api/pages/{id}"), &request).await;
            let _ = this.update(cx, |this, cx| {
                this.renaming_to = None;
                match outcome {
                    // The workspace refetches the tree when the server announces the change.
                    Ok(page) => this.page.title = page.title,
                    Err(error) => cx.emit(PageEvent::Failed(error)),
                }
            });
        })
        .detach();
    }

    // ---- Document sync ----

    /// Sends everything the server does not have yet.
    pub(crate) fn flush(&mut self, cx: &mut Context<Self>) {
        let update = self.doc.updates_since(&self.sent);
        self.sent = self.doc.version();
        if !update.is_empty() {
            cx.emit(PageEvent::Outgoing(update));
        }
    }

    /// Makes `text` the note's text, as an edit made here.
    pub(crate) fn set_body(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.read_only() {
            return;
        }
        match self.doc.set_text(text) {
            Ok(true) => {
                self.flush(cx);
                cx.notify();
            }
            Ok(false) => {}
            Err(error) => log::error!("could not record an edit: {error}"),
        }
    }

    /// Merges a snapshot or an update from the server into the open document.
    pub fn apply_remote(&mut self, data: &[u8], snapshot: bool, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.doc.text();
        if let Err(error) = self.doc.import(data) {
            log::error!("could not merge an update: {error}");
            return;
        }
        if snapshot {
            self.loaded = true;
            // After a reconnect, the server may lack edits made meanwhile:
            // send exactly what its snapshot does not contain.
            if let Ok(server) = PageDoc::from_bytes(data) {
                let missing = self.doc.updates_since(&server.version());
                if !missing.is_empty() {
                    cx.emit(PageEvent::Outgoing(missing));
                }
            }
        }
        self.sent = self.doc.version();

        // Whichever editor is open shows part of the text; bring it up to
        // date and keep the caret on the text it was on.
        let text = self.doc.text();
        if text != before {
            if self.mode == Mode::Source {
                let selection = remap_selection(self.editor.read(cx).selected_range(), &before, &text);
                self.editor.update(cx, |state, cx| {
                    state.set_value(text.clone(), window, cx);
                    state.set_selected_range(selection, cx);
                });
            }
            if let Some(edit) = &mut self.block {
                let caret = self.block_editor.read(cx).selected_range();
                let caret = remap_selection(edit.start + caret.start..edit.start + caret.end, &before, &text);
                let range = remap_selection(edit.start..edit.end, &before, &text);
                (edit.start, edit.end) = (range.start, range.end);
                let value = text[range.clone()].to_owned();
                let caret = caret.start.clamp(range.start, range.end) - range.start
                    ..caret.end.clamp(range.start, range.end) - range.start;
                self.block_editor.update(cx, |state, cx| {
                    if state.value().as_ref() != value {
                        state.set_value(value, window, cx);
                        state.set_selected_range(caret, cx);
                    }
                });
            }
        }
        self.sync_note_editor(&before, window, cx);
        cx.notify();
    }

    /// Fetches a publicly shared page: its document and its relations.
    fn load_shared(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(token) = self.shared.clone() else { return };
        let api = self.api.clone();
        let id = self.page.id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.get::<SharedPage>(&format!("/api/public/{token}/pages/{id}")).await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(page) => {
                    this.relations = page.relations;
                    match proto::b64_decode(&page.snapshot) {
                        Some(bytes) => this.apply_remote(&bytes, true, window, cx),
                        None => log::error!("the shared page's document is not valid base64"),
                    }
                    cx.notify();
                }
                Err(error) => cx.emit(PageEvent::Failed(error)),
            });
        })
        .detach();
    }

    pub fn reload_relations(&mut self, cx: &mut Context<Self>) {
        if self.read_only() {
            return; // they came with the page and do not change under a reader
        }
        let api = self.api.clone();
        let id = self.page.id.clone();
        cx.spawn(async move |this, cx| {
            let outcome = api.get::<PageRelations>(&format!("/api/pages/{id}/relations")).await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(relations) => {
                    this.relations = relations;
                    cx.notify();
                }
                Err(error) => cx.emit(PageEvent::Failed(error)),
            });
        })
        .detach();
    }

    // ---- Editing a block of the note ----

    /// Opens `range` of the note in the block editor, with the caret at
    /// `caret` (a byte offset into the block) or at its end.
    fn edit_block(
        &mut self,
        mut range: Range<usize>,
        caret: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only() || !self.loaded {
            return;
        }
        if let Some(open) = &self.block {
            // Closing the block that is open can remove it, if it was left
            // empty, which moves everything below it.
            let below = range.start >= open.end;
            let length = self.doc.text().len();
            self.end_block_edit(cx);
            let removed = length - self.doc.text().len();
            if below {
                range = range.start - removed..range.end - removed;
            }
        }
        let text = self.doc.text();
        let Some(source) = text.get(range.clone()).map(str::to_owned) else { return };
        let caret = caret.unwrap_or(source.len()).min(source.len());
        self.block = Some(BlockEdit { start: range.start, end: range.end });
        self.block_editor.update(cx, |state, cx| {
            state.set_value(source, window, cx);
            state.set_selected_range(caret..caret, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    /// Starts a new block after everything else.
    fn edit_new_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.end_block_edit(cx);
        let text = self.doc.text();
        let kept = text.trim_end();
        let start = if kept.is_empty() {
            self.set_body("", cx);
            0
        } else {
            // A blank line separates the new block from the one above.
            let separated = format!("{kept}\n\n");
            self.set_body(&separated, cx);
            separated.len()
        };
        self.edit_block(start..start, None, window, cx);
    }

    fn edit_first_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::Page {
            return;
        }
        match blocks::split(&self.doc.text()).first() {
            Some(first) => self.edit_block(first.clone(), Some(0), window, cx),
            None => self.edit_new_block(window, cx),
        }
    }

    fn on_block_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.block else { return };
        let value = self.block_editor.read(cx).value().to_string();
        let text = self.doc.text();
        let (Some(before), Some(after)) = (text.get(..edit.start), text.get(edit.end..)) else { return };
        let changed = format!("{before}{value}{after}");
        let start = edit.start;
        edit.end = start + value.len();
        self.set_body(&changed, cx);

        // A blank line ends a block. What is above the caret's block is shown
        // formatted at once, and the editor keeps only the block being written.
        let caret = self.block_editor.read(cx).selected_range();
        let parts = blocks::split(&value);
        let Some(last) = parts.last() else { return };
        let keep_from = if caret == (value.len()..value.len()) && value.ends_with("\n\n") && last.end + 2 <= value.len()
        {
            value.len() // a new, still empty block
        } else if parts.len() > 1 && caret.start >= last.start {
            last.start
        } else {
            return;
        };
        if let Some(edit) = &mut self.block {
            edit.start = start + keep_from;
        }
        let caret = caret.start - keep_from..caret.end - keep_from;
        self.block_editor.update(cx, |state, cx| {
            state.set_value(value[keep_from..].to_owned(), window, cx);
            state.set_selected_range(caret, cx);
        });
        cx.notify();
    }

    /// Closes the block editor; the block is shown formatted again.
    fn end_block_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.block.take() else { return };
        let text = self.doc.text();
        // A block that was opened and left empty leaves nothing behind, and
        // no more than one blank line between its neighbours.
        if edit.start == edit.end
            && let (Some(before), Some(after)) = (text.get(..edit.start), text.get(edit.start..))
        {
            let (before, after) = (before.trim_end(), after.trim_start_matches(['\n', '\r']));
            let tidy = match (before.is_empty(), after.trim().is_empty()) {
                (_, true) => before.to_owned(),
                (true, false) => after.to_owned(),
                (false, false) => format!("{before}\n\n{after}"),
            };
            self.set_body(&tidy, cx);
        }
        cx.notify();
    }

    /// A key pressed in the block being edited that may mean more than it
    /// does inside one text field. Returns whether it was used here.
    fn block_key(&mut self, key: BlockKey, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(edit) = &self.block else { return false };
        let (start, end) = (edit.start, edit.end);
        let selection = self.block_editor.read(cx).selected_range();
        let value = self.block_editor.read(cx).value().to_string();
        let text = self.doc.text();
        let all = blocks::split(&text);
        let previous = all.iter().rev().find(|block| block.end <= start && block.start < start).cloned();
        let next = all.iter().find(|block| block.start >= end && block.start > start).cloned();
        let at_start = selection == (0..0);
        // Up from the first line and Down from the last leave the block.
        let collapsed = selection.start == selection.end;
        let on_first_line = collapsed && !value[..selection.start.min(value.len())].contains('\n');
        let on_last_line = collapsed && !value[selection.end.min(value.len())..].contains('\n');
        match key {
            BlockKey::Escape => {
                self.end_block_edit(cx);
                window.blur(cx);
                true
            }
            BlockKey::Up if on_first_line => match previous {
                Some(previous) => {
                    self.edit_block(previous, None, window, cx);
                    true
                }
                None => false,
            },
            BlockKey::Down if on_last_line => match next {
                Some(next) => {
                    self.edit_block(next, Some(0), window, cx);
                    true
                }
                None => false,
            },
            // At the very start, Backspace joins this block onto the one above.
            BlockKey::Backspace if at_start => match previous {
                Some(previous) => {
                    let joined = format!("{}{}", &text[..previous.end], &text[start..]);
                    let caret = previous.end - previous.start;
                    self.block = None;
                    self.set_body(&joined, cx);
                    self.edit_block(previous.start..previous.end + (end - start), Some(caret), window, cx);
                    true
                }
                None => false,
            },
            // Enter starts the next block, or the next item of a list. Inside
            // code, tables and quotes it is a plain line break, as is Shift+Enter.
            BlockKey::Enter if selection.start == selection.end && !blocks::is_columnar(&value) => {
                let caret = selection.start;
                let line_start = value[..caret].rfind('\n').map_or(0, |at| at + 1);
                let rest_of_line = value[caret..].split('\n').next().unwrap_or("");
                let line = &value[line_start..caret];
                if value.trim().is_empty() {
                    return true; // nothing to end yet
                }
                if line.trim_start().starts_with('>') {
                    return false;
                }
                let insert = match blocks::next_list_marker(line) {
                    // Splitting an item in the middle stays a plain line break.
                    Some(_) if !rest_of_line.trim().is_empty() => return false,
                    Some((marker, false)) => format!("\n{marker}"),
                    // An empty item ends the list: its marker makes way for a new block.
                    Some((_, true)) => {
                        self.block_editor.update(cx, |state, cx| state.set_selected_range(line_start..caret, cx));
                        if line_start == 0 { String::new() } else { "\n".to_owned() }
                    }
                    None => "\n\n".to_owned(),
                };
                self.block_editor.update(cx, |state, cx| state.replace(insert, window, cx));
                true
            }
            _ => false,
        }
    }

    fn on_block_key(&mut self, key: BlockKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.block_key(key, window, cx) {
            cx.stop_propagation();
        }
    }

    // ---- Rendering ----

    fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        let mut crumbs = h_flex().flex_1().min_w_0().gap_1().text_sm().text_color(cx.theme().muted_foreground);
        // A narrow header has room for the page's own title only.
        for ancestor in self.relations.ancestors.iter().filter(|_| !compact) {
            let id = ancestor.id.clone();
            crumbs = crumbs
                .child(
                    div()
                        .id(SharedString::from(format!("crumb-{id}")))
                        .max_w(px(180.))
                        .truncate()
                        .cursor_pointer()
                        .hover(|style| style.text_color(cx.theme().foreground))
                        .child(ancestor.title.clone())
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(PageEvent::Open(id.clone())))),
                )
                .child("/");
        }
        crumbs = crumbs.child(
            div().min_w_0().truncate().font_medium().text_color(cx.theme().foreground).child(self.page.title.clone()),
        );

        // Note or whiteboard: two views of the same page.
        let is_dark = cx.theme().mode.is_dark();
        let mode_button = |id: &'static str, icon: Icon, tip: &'static str, board: bool, cx: &mut Context<Self>| {
            let on = (self.mode == Mode::Board) == board;
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .w(px(30.))
                .h(px(26.))
                .rounded_md()
                .cursor_pointer()
                .when(on, |this| {
                    let raised = if is_dark { hsla(0., 0., 0.26, 1.) } else { gpui_kit::white() };
                    this.bg(raised).shadow_sm().text_color(cx.theme().foreground)
                })
                .when(!on, |this| {
                    this.text_color(cx.theme().muted_foreground).hover(|style| style.text_color(cx.theme().foreground))
                })
                .child(icon.small())
                .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mode = if board { Mode::Board } else { Mode::Page };
                    if (this.mode == Mode::Board) != board {
                        this.set_mode(mode, window, cx);
                    }
                }))
        };
        let modes = h_flex()
            .flex_shrink_0()
            .p(px(2.))
            .gap(px(2.))
            .rounded_lg()
            .bg(cx.theme().muted)
            .child(mode_button("mode-page", IconName::FileText.into(), "Page", false, cx))
            .child(mode_button("mode-board", gpui_kit::assets::IconName::Workflow.into(), "Whiteboard", true, cx));

        let relations_shown = self.relations_shown(window);
        let view = cx.entity();
        let source = self.mode == Mode::Source;
        let link = net::page_link(net::launch().client.as_deref(), self.api.base(), &self.page.id);
        h_flex()
            .h(px(48.))
            .when(compact, |this| this.px_2().gap_1())
            .when(!compact, |this| this.px_3().gap_3())
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().border)
            .when(compact, |this| {
                this.child(
                    Button::new("show-navigation")
                        .ghost()
                        .small()
                        .icon(IconName::Menu)
                        .tooltip("Pages")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(PageEvent::ShowNavigation))),
                )
            })
            .child(modes)
            .child(crumbs)
            .child(self.render_viewers(compact))
            .when(!self.read_only(), |this| {
                let share = Button::new("share").primary().small().icon(IconName::Globe).on_click(cx.listener(
                    |this, _, window, cx| {
                        crate::share::open_share_dialog(this.api.clone(), this.page.clone(), window, cx);
                    },
                ));
                this.child(if compact { share.tooltip("Share by public link") } else { share.label("Share") }).child(
                    Button::new("page-menu").ghost().small().icon(IconName::Ellipsis).dropdown_menu(
                        move |menu, window, _| {
                            let link = link.clone();
                            menu.item(
                                PopupMenuItem::new(if source { "Show formatted" } else { "Edit as markdown source" })
                                    .on_click(window.listener_for(&view, move |this, _, window, cx| {
                                        this.set_mode(if source { Mode::Page } else { Mode::Source }, window, cx);
                                    })),
                            )
                            .item(PopupMenuItem::new("Copy link to this page").on_click(move |_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                                window.push_notification((NotificationType::Success, "Link copied."), cx);
                            }))
                        },
                    ),
                )
            })
            .when(self.mode != Mode::Board, |this| {
                this.child(
                    Button::new("toggle-relations")
                        .ghost()
                        .small()
                        .icon(IconName::PanelRight)
                        .tooltip("Sub-pages and links")
                        .selected(relations_shown)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.show_relations = Some(!relations_shown);
                            cx.notify();
                        })),
                )
            })
    }

    fn relations_shown(&self, window: &Window) -> bool {
        self.show_relations.unwrap_or(f32::from(window.viewport_size().width) >= RELATIONS_BESIDE_FROM)
    }

    /// The other people on this page, as initials.
    fn render_viewers(&self, compact: bool) -> impl IntoElement {
        let shown = if compact { 1 } else { 3 };
        let mut row = h_flex().gap_1().flex_shrink_0();
        for (ix, viewer) in self.viewers.iter().take(shown).enumerate() {
            row = row.child(
                Button::new(("viewer", ix))
                    .outline()
                    .xsmall()
                    .label(ui::initials(&viewer.name))
                    .tooltip(format!("{} is on this page", viewer.name)),
            );
        }
        if self.viewers.len() > shown {
            let rest: Vec<&str> = self.viewers.iter().skip(shown).map(|viewer| viewer.name.as_str()).collect();
            row = row.child(
                Button::new("viewers-more")
                    .outline()
                    .xsmall()
                    .label(format!("+{}", rest.len()))
                    .tooltip(format!("Also here: {}", rest.join(", "))),
            );
        }
        row
    }

    /// Formatted markdown whose links open pages.
    pub(crate) fn render_markdown(
        &self,
        id: impl Into<ElementId>,
        source: &str,
        selectable: bool,
        cx: &mut Context<Self>,
    ) -> TextView {
        let view = cx.entity().downgrade();
        // Sized in rems like the rest, so that code follows the whiteboard's zoom.
        let style = TextViewStyle::default().code_block(StyleRefinement::default().text_size(rems(0.85)));
        TextView::markdown(id, rendered_markdown(source)).style(style).selectable(selectable).on_link_click(move |url, _, _, cx| {
            let url = url.to_string();
            let _ = view.update(cx, |_, cx| {
                if let Some(id) = url.strip_prefix(PAGE_SCHEME) {
                    cx.emit(PageEvent::Open(id.to_owned()));
                } else if let Some(title) = url.strip_prefix(WIKI_SCHEME) {
                    cx.emit(PageEvent::OpenTitle(percent_decode(title)));
                } else {
                    cx.open_url(&url);
                }
            });
        })
    }

    fn render_title(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.read_only() {
            return div()
                .py(px(6.))
                .text_size(px(34.))
                .line_height(px(42.))
                .font_bold()
                .child(self.page.title.clone())
                .into_any_element();
        }
        let _ = cx;
        Input::new(&self.title)
            .appearance(false)
            .px_0()
            .h(px(54.))
            .text_size(px(34.))
            .line_height(px(42.))
            .font_bold()
            .into_any_element()
    }

    /// One formatted block of the note; a click opens it in the editor.
    fn render_block(&self, text: &str, block: Range<usize>, offset: usize, cx: &mut Context<Self>) -> AnyElement {
        let editable = !self.read_only() && self.loaded;
        let range = offset + block.start..offset + block.end;
        let id = range.start;
        div()
            .id(("block", id))
            .w_full()
            .px_2()
            .py_1()
            .rounded_md()
            .when(editable, |this| {
                this.cursor_text().hover(|style| style.bg(cx.theme().muted.opacity(0.6))).on_click(cx.listener(
                    move |this, _, window, cx| this.edit_block(range.clone(), None, window, cx),
                ))
            })
            // Selecting text is for readers; for an editor a press means "edit here".
            .child(self.render_markdown(("block-text", id), &text[block], !editable, cx))
            .into_any_element()
    }

    /// The note in page mode: formatted blocks, one of which may be open for editing.
    fn render_page(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        let text = self.doc.text();
        let editing = self.block.as_ref().filter(|edit| text.get(edit.start..edit.end).is_some());
        let mut column = v_flex()
            .w_full()
            .max_w(px(COLUMN_WIDTH))
            .mx_auto()
            .min_h_full()
            .when(compact, |this| this.px_3().pt_3())
            .when(!compact, |this| this.px_10().pt_8())
            .gap_1()
            .text_size(px(16.))
            .line_height(px(26.))
            .child(div().px_2().child(self.render_title(cx)));

        let (before, after) = match editing {
            Some(edit) => (&text[..edit.start], Some((&text[edit.end..], edit.end))),
            None => (&text[..], None),
        };
        for block in blocks::split(before) {
            column = column.child(self.render_block(before, block, 0, cx));
        }
        if let Some((after, offset)) = after {
            let columnar = blocks::is_columnar(self.block_editor.read(cx).value().as_ref());
            column = column.child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(cx.theme().muted)
                    // The text field would take these keys for itself.
                    .capture_action(cx.listener(|this, _: &MoveUp, window, cx| this.on_block_key(BlockKey::Up, window, cx)))
                    .capture_action(
                        cx.listener(|this, _: &MoveDown, window, cx| this.on_block_key(BlockKey::Down, window, cx)),
                    )
                    .capture_action(
                        cx.listener(|this, _: &Backspace, window, cx| this.on_block_key(BlockKey::Backspace, window, cx)),
                    )
                    .capture_action(cx.listener(|this, _: &Escape, window, cx| this.on_block_key(BlockKey::Escape, window, cx)))
                    .capture_action(cx.listener(|this, enter: &Enter, window, cx| {
                        if !enter.secondary && !enter.shift {
                            this.on_block_key(BlockKey::Enter, window, cx);
                        }
                    }))
                    .child(
                        Textarea::new(&self.block_editor)
                            .appearance(false)
                            .px_0()
                            .text_size(px(16.))
                            .line_height(px(26.))
                            .when(columnar, |this| this.font_family(cx.theme().mono_font_family.clone())),
                    ),
            );
            for block in blocks::split(after) {
                column = column.child(self.render_block(after, block, offset, cx));
            }
        }

        let editable = !self.read_only() && self.loaded;
        let empty = text.trim().is_empty() && editing.is_none();
        column = column.child(
            // The space below the note: a click there starts a new block.
            div()
                .id("after-blocks")
                .flex_1()
                .min_h(px(200.))
                .px_2()
                .py_1()
                .text_color(cx.theme().muted_foreground)
                .when(empty, |this| {
                    this.child(if !self.loaded {
                        "Loading…"
                    } else if editable {
                        "Click here to write. Markdown is formatted as you go: # heading, - list, **bold**, [[Page title]]."
                    } else {
                        "This page is empty."
                    })
                })
                .when(editable, |this| {
                    this.cursor_text().on_click(cx.listener(|this, _, window, cx| this.edit_new_block(window, cx)))
                }),
        );
        div().id("note-page").flex_1().min_w_0().h_full().overflow_y_scrollbar().child(column)
    }

    /// The note in source mode: one editor over the whole markdown text.
    fn render_source(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(COLUMN_WIDTH))
                    .mx_auto()
                    .h_full()
                    .when(compact, |this| this.px_3().pt_3())
                    .when(!compact, |this| this.px_10().pt_8())
                    .gap_2()
                    .child(div().px_2().child(self.render_title(cx)))
                    .child(
                        div().flex_1().min_h_0().child(
                            Editor::new(&self.editor)
                                .appearance(false)
                                .bordered(false)
                                .readonly(!self.loaded)
                                .h_full()
                                .text_size(px(15.)),
                        ),
                    ),
            )
    }

    /// The panel of sub-pages and links; `beside` the note, or instead of it.
    fn render_relations(&self, beside: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let section = |title: &'static str, cx: &mut Context<Self>| {
            div().pt_3().pb_1().text_xs().font_semibold().text_color(cx.theme().muted_foreground).child(title)
        };
        let link = |key: String, page: &PageBrief, detail: Option<String>, cx: &mut Context<Self>| {
            let id = page.id.clone();
            v_flex()
                .id(SharedString::from(key))
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .hover(|style| style.bg(cx.theme().accent))
                .child(div().text_sm().truncate().child(page.title.clone()))
                .when_some(detail, |this, detail| {
                    this.child(div().text_xs().text_color(cx.theme().muted_foreground).truncate().child(detail))
                })
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(PageEvent::Open(id.clone()))))
        };
        let describe = |relation: &Relation, incoming: bool| -> Option<String> {
            let board = relation.board.as_ref().map(|b| b.title.as_str()).unwrap_or("");
            match relation.kind {
                LinkKind::Wikilink => None,
                LinkKind::BoardCard if incoming => Some("shows this page on its whiteboard".into()),
                LinkKind::BoardCard => Some("card on this whiteboard".into()),
                LinkKind::BoardEdge => Some(match &relation.label {
                    Some(label) => format!("“{label}” · whiteboard of {board}"),
                    None => format!("connected · whiteboard of {board}"),
                }),
            }
        };

        let mut panel = v_flex()
            .id("relations")
            .h_full()
            .px_3()
            .pb_4()
            .when(beside, |this| this.w(px(260.)).flex_shrink_0().border_l_1().border_color(cx.theme().border))
            .when(!beside, |this| this.flex_1().min_w_0())
            .overflow_y_scrollbar();

        panel = panel.child(section("SUB-PAGES", cx));
        if self.relations.children.is_empty() {
            panel = panel.child(div().px_2().text_sm().text_color(cx.theme().muted_foreground).child("None"));
        }
        for (i, child) in self.relations.children.iter().enumerate() {
            panel = panel.child(link(format!("child-{i}"), child, None, cx));
        }

        for (heading, list, incoming) in
            [("LINKS FROM THIS PAGE", &self.relations.outgoing, false), ("LINKED FROM", &self.relations.incoming, true)]
        {
            panel = panel.child(section(heading, cx));
            if list.is_empty() {
                panel = panel.child(div().px_2().text_sm().text_color(cx.theme().muted_foreground).child("None"));
            }
            for (i, relation) in list.iter().enumerate() {
                let key = format!("{}-{i}", if incoming { "in" } else { "out" });
                panel = match &relation.page {
                    Some(page) => panel.child(link(key, page, describe(relation, incoming), cx)),
                    // A link to a page that does not exist, or a text note on a whiteboard.
                    None => {
                        let text = relation.target_title.clone().unwrap_or_default();
                        let detail = match relation.kind {
                            LinkKind::Wikilink => "no page with this title yet".to_owned(),
                            _ => describe(relation, incoming).unwrap_or_default(),
                        };
                        panel.child(
                            v_flex()
                                .px_2()
                                .py_1()
                                .child(div().text_sm().truncate().text_color(cx.theme().muted_foreground).child(text))
                                .child(div().text_xs().text_color(cx.theme().muted_foreground).truncate().child(detail)),
                        )
                    }
                };
            }
        }
        panel
    }
}

impl Render for PageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(window, cx).into_any_element();
        let relations = self.relations_shown(window);
        let body = if self.mode == Mode::Board {
            self.render_board(window, cx).into_any_element()
        } else if relations && ui::is_compact(window) {
            // No room for both: the panel takes the note's place until it is closed.
            h_flex().flex_1().min_h_0().child(self.render_relations(false, cx)).into_any_element()
        } else {
            let note = match self.mode {
                Mode::Source => self.render_source(window, cx).into_any_element(),
                _ => self.render_page(window, cx).into_any_element(),
            };
            h_flex()
                .flex_1()
                .min_h_0()
                .child(note)
                .when(relations, |this| this.child(self.render_relations(true, cx)))
                .into_any_element()
        };
        v_flex().size_full().child(header).child(body)
    }
}

/// Markdown for display: `[[Title]]` links become ordinary links that the
/// read view can route.
pub(crate) fn rendered_markdown(source: &str) -> String {
    let mut out = String::with_capacity(source.len() + 64);
    let mut cursor = 0;
    for link in parse_links(source) {
        let LinkTarget::Title(title) = &link.target else { continue };
        out.push_str(&source[cursor..link.start]);
        let shown = link.alias.as_deref().unwrap_or(title);
        // The title as written, so that a page created by following the
        // link gets it; matching against existing pages ignores case.
        out.push_str(&format!("[{shown}]({WIKI_SCHEME}{})", percent_encode(title.trim())));
        cursor = link.end;
    }
    out.push_str(&source[cursor..]);
    out
}

pub fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| text.get(i + 1..i + 3)).flatten();
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Where a selection (byte offsets) lands after `old` was replaced by `new`.
/// Text before the changed region keeps its offset, text after it shifts by
/// the change in length, and a caret inside the region moves to its end.
pub(crate) fn remap_selection(selection: Range<usize>, old: &str, new: &str) -> Range<usize> {
    let (old_bytes, new_bytes) = (old.as_bytes(), new.as_bytes());
    let mut prefix = old_bytes.iter().zip(new_bytes).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let max_suffix = old_bytes.len().min(new_bytes.len()) - prefix;
    let mut suffix =
        old_bytes.iter().rev().zip(new_bytes.iter().rev()).take(max_suffix).take_while(|(a, b)| a == b).count();
    while !old.is_char_boundary(old_bytes.len() - suffix) {
        suffix -= 1;
    }
    let map = |offset: usize| -> usize {
        let offset = offset.min(old_bytes.len());
        if offset <= prefix {
            offset
        } else if offset >= old_bytes.len() - suffix {
            new_bytes.len() - (old_bytes.len() - offset)
        } else {
            new_bytes.len() - suffix
        }
    };
    map(selection.start)..map(selection.end)
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports its own `test` attribute, which would shadow the standard one.
    use super::{percent_decode, percent_encode, remap_selection, rendered_markdown};

    #[test]
    fn wikilinks_render_as_routable_links() {
        let md = rendered_markdown("See [[Road Map|the plan]] and [[Заметки]], not `[[code]]` or [x](page:abc).");
        assert_eq!(
            md,
            "See [the plan](wiki:Road%20Map) and [Заметки](wiki:%D0%97%D0%B0%D0%BC%D0%B5%D1%82%D0%BA%D0%B8), not `[[code]]` or [x](page:abc)."
        );
        assert_eq!(percent_decode("road%20map"), "road map");
        assert_eq!(percent_decode(&percent_encode("Заметки & идеи")), "Заметки & идеи");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn selection_follows_remote_edits() {
        // Insert before the caret: it shifts right.
        assert_eq!(remap_selection(6..6, "hello world", "oh, hello world"), 10..10);
        // Insert after the caret: it stays.
        assert_eq!(remap_selection(2..2, "hello world", "hello brave world"), 2..2);
        // The text around the caret is replaced: it lands at the end of the change.
        assert_eq!(remap_selection(7..7, "hello world", "hello there"), 11..11);
        // Deleting before a selection keeps it on the same text.
        assert_eq!(remap_selection(6..11, "hello world", "world"), 0..5);
        // Offsets never split a multi-byte character.
        let moved = remap_selection(4..4, "привет", "привет!");
        assert!("привет!".is_char_boundary(moved.start));
        // A caret at the very end stays put when text is appended after it,
        // and an out-of-range offset is clamped.
        assert_eq!(remap_selection(99..99, "abc", "abcd"), 3..3);
    }
}
