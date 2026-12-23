//! One open page: its title, its note and its whiteboard.
//!
//! The note is markdown. In page mode it is shown and edited formatted, the
//! way it reads; source mode edits the markdown text itself.

use std::collections::HashMap;
use std::ops::Range;

use clown_core::doc::{History, VersionVector};
use clown_core::links::{PAGE_SCHEME, USER_SCHEME, normalize_title};
use clown_core::proto::CursorAt;
use clown_core::*;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::calendar::{Calendar, CalendarEvent, CalendarState};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::board::BoardUi;
use crate::comments::{CardThreads, CommentsView, Spot};
use crate::net::{self, Api, NetError, PickedFile};
use crate::peers::Peers;
use crate::rich::{Caret, RichEditor, RichEvent};
use crate::theme;
use crate::ui::{self, PagePicker, Picked};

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
    /// This person's cursor moved: tell the others on the page.
    Cursor(Option<CursorAt>),
    /// Show the page list; on a narrow window it is not beside the page.
    ShowNavigation,
    /// The page was switched between note and whiteboard.
    ModeChanged,
    /// Show the graph around this page.
    ShowInGraph(Id),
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
    /// Undo and redo of this page's edits, note and whiteboard alike.
    history: History,
    /// The whole note, for source mode.
    pub(crate) editor: Entity<EditorState>,
    /// The note, formatted, in page mode.
    pub(crate) note: Entity<RichEditor>,
    /// The card being written in on the whiteboard.
    pub(crate) note_editor: Entity<RichEditor>,
    /// The scroll position of the note in page mode.
    note_scroll: ScrollHandle,
    /// The part of the window that could be seen when last drawn. When it
    /// shrinks, as it does when a phone's keyboard comes up, the caret is
    /// brought back into view.
    last_visible: Bounds<Pixels>,
    /// The dialog choosing a page to link to, while it is open.
    link_picker: Option<(Entity<PagePicker>, Subscription)>,
    /// The calendar, while a due date is chosen in it.
    date_picker: Option<Subscription>,
    /// Events of the history dialog, while it may be open.
    history_dialog: Option<Subscription>,
    mode: Mode,
    relations: PageRelations,
    pub(crate) board: BoardUi,
    /// The public link this page is read through, if any. Such a page
    /// cannot be changed and does not follow live edits.
    shared: Option<String>,
    /// Other people who have the page open right now.
    viewers: Vec<Viewer>,
    /// Where they are on it.
    pub(crate) peers: Peers,
    pub(crate) comments: Option<(Entity<CommentsView>, Subscription)>,
    /// Whether the comments panel is shown; it takes the relations' place.
    pub(crate) comments_open: bool,
    /// What to bring into view once it is here.
    pub(crate) awaited: Option<Spot>,
    /// Per card of the whiteboard, the open threads about it.
    pub(crate) card_threads: HashMap<Id, CardThreads>,
    /// Whether the relations panel is shown; `None` follows the window width.
    show_relations: Option<bool>,
    /// The heading last chosen in the panel's contents, until the note is
    /// scrolled by hand: near the end of a page it cannot reach the top of
    /// the view, yet it is the one being read.
    contents_pick: Option<usize>,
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
        let note = cx.new(|cx| RichEditor::new(window, cx));
        let note_editor = cx.new(|cx| RichEditor::new(window, cx));
        let read_only = shared.is_some();
        for editor in [&note, &note_editor] {
            editor.update(cx, |editor, cx| editor.set_read_only(read_only, cx));
        }
        note.update(cx, |note, _| note.page = Some(page.id.clone()));
        note_editor.update(cx, |editor, _| editor.empty_text = "Write here…".into());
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
            cx.subscribe_in(&note, window, |this, editor, event: &RichEvent, window, cx| {
                this.on_rich_event(editor.clone(), event, window, cx)
            }),
            cx.subscribe_in(&note_editor, window, |this, editor, event: &RichEvent, window, cx| {
                this.on_rich_event(editor.clone(), event, window, cx)
            }),
        ];
        let doc = PageDoc::new();
        let history = doc.history();
        Self {
            api,
            history,
            sent: doc.version(),
            doc,
            loaded: false,
            titles: pages.iter().map(|p| (p.id.clone(), p.title.clone())).collect(),
            page,
            title,
            renaming_to: None,
            editor,
            note,
            note_editor,
            link_picker: None,
            date_picker: None,
            history_dialog: None,
            note_scroll: ScrollHandle::new(),
            last_visible: Bounds::default(),
            mode,
            relations: PageRelations::default(),
            board: BoardUi::new(ui::is_compact(window), cx.focus_handle()),
            shared,
            viewers: Vec::new(),
            peers: Peers::default(),
            comments: None,
            comments_open: false,
            awaited: None,
            card_threads: HashMap::new(),
            show_relations: None,
            contents_pick: None,
            _subscriptions,
        }
    }

    pub(crate) fn mode(&self) -> Mode {
        self.mode
    }

    pub(crate) fn loaded(&self) -> bool {
        self.loaded
    }

    pub(crate) fn has_viewers(&self) -> bool {
        !self.viewers.is_empty()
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
            let request = UpdatePageRequest { title: Some(title), ..Default::default() };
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

    /// Sets whether the page opens on its whiteboard or on its note.
    fn set_default_mode(&mut self, whiteboard: bool, window: &mut Window, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let id = self.page.id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let request = UpdatePageRequest { whiteboard: Some(whiteboard), ..Default::default() };
            let outcome = api.patch::<PageMeta>(&format!("/api/pages/{id}"), &request).await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(page) => {
                    this.page.whiteboard = page.whiteboard;
                    window.push_notification(
                        (
                            NotificationType::Success,
                            if page.whiteboard {
                                "This page now opens on its whiteboard."
                            } else {
                                "This page now opens on its note."
                            },
                        ),
                        cx,
                    );
                    // The address leaves out the mode a page opens in.
                    cx.emit(PageEvent::ModeChanged);
                    cx.notify();
                }
                Err(error) => cx.emit(PageEvent::Failed(error)),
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
                self.history.edited();
                // The formatted note follows edits made in the other views.
                let text = self.doc.text();
                self.note.update(cx, |note, cx| note.set_markdown(&text, Caret::Keep, cx));
                self.show_peers(cx);
                self.show_threads(cx);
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
            self.note.update(cx, |note, cx| note.set_markdown(&text, Caret::Keep, cx));
        }
        self.sync_note_editor(&before, window, cx);
        self.show_peers(cx);
        self.show_threads(cx);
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

    // ---- Editing ----

    fn on_rich_event(&mut self, editor: Entity<RichEditor>, event: &RichEvent, window: &mut Window, cx: &mut Context<Self>) {
        let on_board = editor == self.note_editor;
        match event {
            RichEvent::Changed => {
                if on_board {
                    self.on_note_edit(cx);
                } else {
                    let text = editor.read(cx).markdown().to_owned();
                    self.set_body(&text, cx);
                }
            }
            RichEvent::Undo => self.undo(false, window, cx),
            RichEvent::Redo => self.undo(true, window, cx),
            RichEvent::OpenLink(url) => self.open_link(url, cx),
            RichEvent::PickPage { embed } => self.pick_page_link(editor, *embed, window, cx),
            RichEvent::PickDate => self.pick_date(editor, window, cx),
            RichEvent::Blur => {
                let picking = self.link_picker.is_some() || self.date_picker.is_some();
                if on_board && !editor.read(cx).is_focused(window) && !picking {
                    self.stop_note_edit(cx);
                }
            }
            RichEvent::ExitUp => {
                if !on_board && !self.read_only() {
                    self.title.update(cx, |state, cx| state.focus(window, cx));
                }
            }
            RichEvent::Upload { media } => {
                let accept = if *media { net::Accept::Media } else { net::Accept::Any };
                let files = net::pick_files(accept, true, cx);
                cx.spawn_in(window, async move |this, cx| {
                    let files = files.await;
                    let _ = this.update_in(cx, |this, window, cx| this.upload(files, window, cx));
                })
                .detach();
            }
            #[cfg(not(target_family = "wasm"))]
            RichEvent::DropFiles(paths) => {
                let files = paths.iter().cloned().filter_map(net::file_at).collect();
                self.upload(files, window, cx);
            }
            #[cfg(target_family = "wasm")]
            RichEvent::DropFiles(_) => {}
            RichEvent::PasteImage(image) => self.upload_image(image.clone(), window, cx),
            RichEvent::Comment => self.comment_on_text(&editor, window, cx),
            RichEvent::PickMark(id) => self.pick_thread(id, window, cx),
            // For editors whose text is sent, such as a comment's.
            RichEvent::Submit => {}
        }
    }

    // ---- Files ----

    /// Uploads files and puts them in the note: pictures and videos where
    /// they can be seen, anything else as a link.
    pub fn upload(&mut self, files: Vec<PickedFile>, window: &mut Window, cx: &mut Context<Self>) {
        self.upload_to(files, None, window, cx);
    }

    /// Uploads files dropped or pasted on the whiteboard: each becomes a
    /// note at `at` (the next a little below), showing a picture or video,
    /// or linking any other file.
    pub(crate) fn upload_onto_board(
        &mut self,
        files: Vec<PickedFile>,
        at: (f64, f64),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.upload_to(files, Some(at), window, cx);
    }

    fn upload_to(
        &mut self,
        files: Vec<PickedFile>,
        onto_board: Option<(f64, f64)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only() || files.is_empty() {
            return;
        }
        for (index, file) in files.into_iter().enumerate() {
            let api = self.api.clone();
            let path = format!("/api/orgs/{}/blobs?name={}", self.page.org_id, percent_encode(&file.name));
            let at = onto_board.map(|(x, y)| (x + 40. * index as f64, y + 40. * index as f64));
            window.push_notification((NotificationType::Info, format!("Uploading {}…", file.name)), cx);
            cx.spawn_in(window, async move |this, cx| {
                let outcome = api.upload::<BlobInfo>(&path, &file).await;
                let _ = this.update_in(cx, |this, window, cx| match (outcome, at) {
                    (Ok(info), Some(at)) => this.paste_note(board_card(&info), at, cx),
                    (Ok(info), None) => this.place_file(&info, window, cx),
                    (Err(error), _) => cx.emit(PageEvent::Failed(error)),
                });
            })
            .detach();
        }
    }

    /// Uploads a pasted picture into the note being written.
    fn upload_image(&mut self, image: std::sync::Arc<Image>, window: &mut Window, cx: &mut Context<Self>) {
        self.upload_pasted(image, None, window, cx);
    }

    /// Uploads a picture pasted on the whiteboard into a new note at `at`.
    pub(crate) fn upload_image_onto_board(
        &mut self,
        image: std::sync::Arc<Image>,
        at: (f64, f64),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.upload_pasted(image, Some(at), window, cx);
    }

    fn upload_pasted(
        &mut self,
        image: std::sync::Arc<Image>,
        onto_board: Option<(f64, f64)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only() {
            return;
        }
        let (extension, mime) = match image.format {
            ImageFormat::Png => ("png", "image/png"),
            ImageFormat::Jpeg => ("jpg", "image/jpeg"),
            ImageFormat::Webp => ("webp", "image/webp"),
            ImageFormat::Gif => ("gif", "image/gif"),
            ImageFormat::Svg => ("svg", "image/svg+xml"),
            ImageFormat::Bmp => ("bmp", "image/bmp"),
            _ => ("png", "image/png"),
        };
        let api = self.api.clone();
        let path = format!("/api/orgs/{}/blobs?name=pasted-image.{extension}", self.page.org_id);
        let bytes = image.bytes.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = api.upload_bytes::<BlobInfo>(&path, bytes, mime).await;
            let _ = this.update_in(cx, |this, window, cx| match (outcome, onto_board) {
                (Ok(info), Some(at)) => this.paste_note(board_card(&info), at, cx),
                (Ok(info), None) => this.place_file(&info, window, cx),
                (Err(error), _) => cx.emit(PageEvent::Failed(error)),
            });
        })
        .detach();
    }

    /// Where a file was dropped or pasted on a desktop whiteboard, in
    /// window coordinates: the board's own pointer, or else its middle.
    pub(crate) fn drop_point(&self, at: Option<Point<Pixels>>) -> (f64, f64) {
        match at {
            Some(at) => self.board_point(at),
            None => self.paste_point(),
        }
    }

    /// Puts an uploaded file where the user is writing.
    fn place_file(&mut self, info: &BlobInfo, window: &mut Window, cx: &mut Context<Self>) {
        let media = info.mime.starts_with("image/") || info.mime.starts_with("video/");
        let path = info.path();
        if self.mode == Mode::Source {
            let mut text = self.doc.text();
            let line = if media { format!("![{}]({path})", info.name) } else { format!("[{}]({path})", info.name) };
            if !text.trim().is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&line);
            self.set_body(&text, cx);
            self.editor.update(cx, |state, cx| state.set_value(text, window, cx));
            return;
        }
        let editing_card = self.note_editor.read(cx).is_focused(window);
        let editor = if editing_card { self.note_editor.clone() } else { self.note.clone() };
        editor.update(cx, |editor, cx| {
            if media {
                editor.insert_media(&path, &info.name, cx);
            } else {
                editor.insert_file_link(&info.name, &path, cx);
            }
        });
    }

    /// Makes the edits made by `change` one step to undo.
    pub(crate) fn undo_as_one<T>(&mut self, change: impl FnOnce(&mut Self) -> T) -> T {
        self.history.checkpoint();
        self.history.group_start();
        let result = change(self);
        self.history.group_end();
        self.history.checkpoint();
        result
    }

    /// Records that an edit was made here, for undo.
    pub(crate) fn undo_edited(&mut self) {
        self.history.edited();
    }

    /// Undoes (or redoes) the last edit made here, in the note or on the whiteboard.
    pub(crate) fn undo(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() || !self.loaded {
            return;
        }
        let before = self.doc.text();
        let done = if redo { self.history.redo() } else { self.history.undo() };
        if !done {
            return;
        }
        self.flush(cx);
        let text = self.doc.text();
        if text != before {
            self.note.update(cx, |note, cx| note.set_markdown(&text, Caret::AtChange, cx));
            if self.mode == Mode::Source {
                self.editor.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
            }
        }
        self.sync_note_editor(&before, window, cx);
        self.show_peers(cx);
        self.show_threads(cx);
        cx.notify();
    }

    pub(crate) fn open_link(&mut self, url: &str, cx: &mut Context<Self>) {
        if blob_id_of(url).is_some() {
            crate::media::open(url, cx);
        } else if let Some(id) = url.strip_prefix(PAGE_SCHEME) {
            cx.emit(PageEvent::Open(id.to_owned()));
        } else if let Some(title) = url.strip_prefix(WIKI_SCHEME) {
            cx.emit(PageEvent::OpenTitle(title.to_owned()));
        } else if !url.starts_with(USER_SCHEME) {
            cx.open_url(url);
        }
    }

    /// Asks which page to link to, or to show, then puts it in at the caret.
    fn pick_page_link(&mut self, editor: Entity<RichEditor>, embed: bool, window: &mut Window, cx: &mut Context<Self>) {
        let pages: Vec<(Id, String)> = self.titles.iter().map(|(id, title)| (id.clone(), title.clone())).collect();
        let picker = cx.new(|cx| PagePicker::new(pages, window, cx));
        let subscription = cx.subscribe_in(&picker, window, move |this, _, Picked(id): &Picked, window, cx| {
            let title = this.titles.get(id).cloned().unwrap_or_else(|| UNTITLED.to_owned());
            this.link_picker = None;
            window.close_dialog(cx);
            let target = format!("{PAGE_SCHEME}{id}");
            if embed {
                // By its title, as other programs write it, where that is clear.
                let same = |other: &&String| normalize_title(other) == normalize_title(&title);
                let clear = !title.trim().is_empty()
                    && !title.contains(['[', ']', '|', '#'])
                    && this.titles.values().filter(same).count() == 1;
                let target = if clear { format!("{WIKI_SCHEME}{}", title.trim()) } else { target };
                editor.update(cx, |editor, cx| editor.insert_embed(&title, &target, window, cx));
                return;
            }
            editor.update(cx, |editor, cx| editor.insert_page_link(&title, &target, window, cx));
        });
        self.link_picker = Some((picker.clone(), subscription));
        window.open_dialog(cx, move |dialog, window, _| {
            dialog.title(if embed { "Embed a page" } else { "Link to page" }).width(ui::dialog_width(480., window)).child(picker.clone())
        });
    }

    /// Asks for the due date of the to-do with the caret.
    fn pick_date(&mut self, editor: Entity<RichEditor>, window: &mut Window, cx: &mut Context<Self>) {
        let known = editor.read(cx).due();
        let calendar = cx.new(|cx| {
            let mut state = CalendarState::new(window, cx);
            if let Some(date) = known.as_ref().and_then(|date| date.parse::<jiff::civil::Date>().ok()) {
                state.set_date(date, window, cx);
            }
            state
        });
        // What every way to choose a date does with it.
        let chosen = {
            let (view, editor) = (cx.entity(), editor.clone());
            move |date: Option<String>, window: &mut Window, cx: &mut App| {
                window.close_dialog(cx);
                editor.update(cx, |editor, cx| editor.set_due(date.as_deref(), window, cx));
                view.update(cx, |view, _| view.date_picker = None);
            }
        };
        let on_calendar = chosen.clone();
        self.date_picker = Some(cx.subscribe_in(&calendar, window, move |_, _, event: &CalendarEvent, window, cx| {
            let CalendarEvent::Selected(date) = event;
            if let Some(date) = date.start().map(|date| date.to_string()) {
                let on_calendar = on_calendar.clone();
                window.defer(cx, move |window, cx| on_calendar(Some(date), window, cx));
            }
        }));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, _| {
            let today = net::now_ms() + net::local_offset_ms();
            let in_days = |days: i64| ui::format_date(today + days * 86_400_000);
            let quick = |id: &'static str, label: &'static str, date: Option<String>| {
                let chosen = chosen.clone();
                Button::new(id).outline().small().label(label).on_click(move |_, window, cx| chosen(date.clone(), window, cx))
            };
            let view = view.clone();
            dialog
                .title("Due date")
                .width(ui::dialog_width(360., window))
                .on_cancel(move |_, _, cx| {
                    let _ = view.update(cx, |view, _| view.date_picker = None);
                    true
                })
                .child(
                    v_flex()
                        .gap_3()
                        .items_center()
                        .child(
                            h_flex()
                                .gap_1()
                                .flex_wrap()
                                .child(quick("due-today", "Today", Some(in_days(0))))
                                .child(quick("due-tomorrow", "Tomorrow", Some(in_days(1))))
                                .child(quick("due-week", "In a week", Some(in_days(7))))
                                .when(known.is_some(), |this| this.child(quick("due-none", "No date", None))),
                        )
                        .child(Calendar::new(&calendar).first_day_of_week(jiff::civil::Weekday::Monday)),
                )
        });
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| crate::history::HistoryView::new(self.api.clone(), self.page.id.clone(), window, cx));
        let subscription = cx.subscribe_in(&view, window, |this, _, event: &crate::history::HistoryEvent, window, cx| {
            match event {
                crate::history::HistoryEvent::Restored => {
                    window.close_dialog(cx);
                    window.push_notification((NotificationType::Success, "The page was rolled back."), cx);
                }
                crate::history::HistoryEvent::Failed(error) => cx.emit(PageEvent::Failed(error.clone())),
            }
            let _ = this;
        });
        self.history_dialog = Some(subscription);
        window.open_dialog(cx, move |dialog, window, _| {
            dialog.title("Page history").width(ui::dialog_width(900., window)).child(view.clone())
        });
    }

    fn edit_first_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::Page && self.loaded && !self.read_only() {
            self.note.update(cx, |note, cx| note.focus_start(window, cx));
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
        let whiteboard = self.page.whiteboard;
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
            .child(self.render_viewers(compact, cx))
            .when(!self.read_only(), |this| {
                let share = Button::new("share").primary().small().icon(IconName::Globe).on_click(cx.listener(
                    |this, _, window, cx| {
                        crate::share::open_share_dialog(this.api.clone(), this.page.clone(), window, cx);
                    },
                ));
                // Local notes have no server to share from or keep history on.
                let local = self.api.is_local();
                this.when(!local, |this| {
                    this.child(if compact { share.tooltip("Share by public link") } else { share.label("Share") })
                })
                .child(
                    Button::new("page-menu").ghost().small().icon(IconName::Ellipsis).dropdown_menu(
                        move |menu, window, _| {
                            let link = link.clone();
                            menu.item(
                                PopupMenuItem::new(if source { "Show formatted" } else { "Edit as markdown source" })
                                    .on_click(window.listener_for(&view, move |this, _, window, cx| {
                                        this.set_mode(if source { Mode::Page } else { Mode::Source }, window, cx);
                                    })),
                            )
                            .item(
                                PopupMenuItem::new("Open as whiteboard by default").checked(whiteboard).on_click(
                                    window.listener_for(&view, move |this, _, window, cx| {
                                        this.set_default_mode(!whiteboard, window, cx);
                                    }),
                                ),
                            )
                            .item(PopupMenuItem::new("Show in graph").on_click(window.listener_for(
                                &view,
                                move |this, _, _, cx| cx.emit(PageEvent::ShowInGraph(this.page.id.clone())),
                            )))
                            .when(!local, |menu| {
                                menu.item(PopupMenuItem::new("Page history…").on_click(window.listener_for(
                                    &view,
                                    move |this, _, window, cx| this.open_history(window, cx),
                                )))
                            })
                            .item(PopupMenuItem::new("Copy link to this page").on_click(move |_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                                window.push_notification((NotificationType::Success, "Link copied."), cx);
                            }))
                        },
                    ),
                )
            })
            .when_some(self.comments().filter(|view| view.read(cx).known()), |this, view| {
                let open = view.read(cx).open_count();
                this.child(
                    Button::new("toggle-comments")
                        .ghost()
                        .small()
                        .icon(gpui_kit::assets::IconName::MessageSquare)
                        .when(open > 0, |this| this.label(open.to_string()))
                        .tooltip("Comments")
                        .selected(self.comments_open)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_comments(cx))),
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
                            this.comments_open = false;
                            cx.notify();
                        })),
                )
            })
    }

    fn relations_shown(&self, window: &Window) -> bool {
        !self.comments_open && self.show_relations.unwrap_or(f32::from(window.viewport_size().width) >= RELATIONS_BESIDE_FROM)
    }

    /// The other people on this page, as initials.
    fn render_viewers(&self, compact: bool, cx: &App) -> impl IntoElement + use<> {
        let shown = if compact { 1 } else { 3 };
        let mut row = h_flex().gap_1().flex_shrink_0();
        for (ix, viewer) in self.viewers.iter().take(shown).enumerate() {
            row = row.child(
                Button::new(("viewer", ix))
                    .outline()
                    .xsmall()
                    .label(ui::initials(&viewer.name))
                    // The colour their caret has.
                    .border_color(theme::person(&viewer.id, cx))
                    .text_color(theme::person(&viewer.id, cx))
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

    /// The note in page mode, formatted and edited in place.
    fn render_page(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        let editable = !self.read_only() && self.loaded;
        let empty = self.doc.text().trim().is_empty();
        // How much of the window a phone's keyboard covers.
        let hidden_below = (window.viewport_size().height - window.fully_visible_bounds().bottom()).max(px(0.));
        let column = v_flex()
            .w_full()
            .max_w(px(COLUMN_WIDTH))
            .mx_auto()
            .min_h_full()
            .when(compact, |this| this.px_3().pt_3())
            .when(!compact, |this| this.px_10().pt_8())
            .gap_1()
            .child(div().px_2().child(self.render_title(cx)))
            .child(if !self.loaded {
                div().px_2().text_color(cx.theme().muted_foreground).child("Loading…").into_any_element()
            } else if empty && !editable {
                div().px_2().text_color(cx.theme().muted_foreground).child("This page is empty.").into_any_element()
            } else {
                div().px_2().child(self.note.clone()).into_any_element()
            })
            .child(
                // The space below the note: a click there writes on at its end.
                // It also lets the last lines scroll up above a phone's keyboard.
                div().id("after-blocks").flex_1().min_h(px(200.) + hidden_below).when(editable, |this| {
                    this.cursor_text().on_click(cx.listener(|this, _, window, cx| {
                        this.note.update(cx, |note, cx| note.focus_new_block_at_end(window, cx));
                    }))
                }),
            );
        // Keep the caret in view while writing.
        if self.note.read(cx).is_focused(window) {
            cx.on_next_frame(window, |this, window, cx| {
                let Some(caret) = this.note.update(cx, |note, _| note.take_reveal()) else { return };
                // What lies under a phone's keyboard does not count as seen.
                let mut view = this.note_scroll.bounds();
                let visible = window.fully_visible_bounds();
                if visible.bottom() < view.bottom() {
                    view.size.height = (visible.bottom() - view.top()).max(px(80.));
                }
                let margin = px(48.);
                let mut offset = this.note_scroll.offset();
                if caret.bottom() > view.bottom() - margin {
                    offset.y -= caret.bottom() - (view.bottom() - margin);
                } else if caret.top() < view.top() + margin {
                    offset.y = (offset.y + (view.top() + margin - caret.top())).min(px(0.));
                } else {
                    return;
                }
                this.note_scroll.set_offset(offset);
                cx.notify();
            });
        }
        div()
            .id("note-page")
            .flex_1()
            .min_w_0()
            .h_full()
            .track_scroll(&self.note_scroll)
            .overflow_y_scroll()
            .on_scroll(cx.listener(|this, _, _, _| this.contents_pick = None))
            .vertical_scrollbar(&self.note_scroll)
            .when(editable, |this| this.accept_dropped_files(cx))
            .child(column)
    }

    /// The note in source mode: one editor over the whole markdown text.
    fn render_source(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = ui::is_compact(window);
        v_flex()
            .id("source-page")
            .flex_1()
            .min_w_0()
            .h_full()
            .when(!self.read_only() && self.loaded, |this| this.accept_dropped_files(cx))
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

    /// The "On this page" section of the panel: the note's headings, indented
    /// by level. A click scrolls the note to one; the one being read (the
    /// last whose top has passed near the top of the view) is drawn brighter.
    fn render_contents(&self, beside: bool, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let note = self.note.read(cx);
        let headings = note.headings();
        let Some(top_level) = headings.iter().map(|h| h.level).min() else { return Vec::new() };
        let view = self.note_scroll.bounds();
        let reading_line = view.top() + px(64.);
        let top_of = |block: usize| note.block_bounds(block).map(|bounds| bounds.top());
        let in_view = |block: usize| top_of(block).is_some_and(|top| top >= view.top() && top < view.bottom());
        // Above the first heading, the first one in view is the one coming up.
        let current = self
            .contents_pick
            .filter(|&block| in_view(block))
            .or_else(|| {
                headings.iter().rev().find(|h| top_of(h.block).is_some_and(|top| top <= reading_line)).map(|h| h.block)
            })
            .or_else(|| headings.iter().find(|h| in_view(h.block)).map(|h| h.block));
        // The note is laid out after this panel: once it has been, look again.
        // Beside the note only; in its place, the note is not drawn at all.
        if beside && top_of(headings[0].block).is_none() {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        let mut rows = Vec::new();
        for heading in headings {
            let block = heading.block;
            let color = if current == Some(block) { cx.theme().foreground } else { cx.theme().muted_foreground };
            rows.push(
                div()
                    .id(("heading", block))
                    .pl(px(8. + 12. * f32::from(heading.level - top_level)))
                    .pr_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().accent))
                    .text_sm()
                    .text_color(color)
                    .truncate()
                    .child(heading.text)
                    .on_click(cx.listener(move |this, _, window, cx| this.scroll_to_block(block, window, cx)))
                    .into_any_element(),
            );
        }
        rows
    }

    /// Scrolls the note so block `ix` is near the top of the view. On a
    /// narrow window the panel stands in for the note: it closes first, and
    /// the note scrolls once it has been drawn again.
    fn scroll_to_block(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.contents_pick = Some(ix);
        if !ui::is_compact(window) {
            self.reveal_block(ix, cx);
            return;
        }
        self.show_relations = Some(false);
        cx.notify();
        // The first callback runs as the next frame starts, before the note
        // is drawn; the second, after it has been.
        cx.on_next_frame(window, move |_, window, cx| {
            cx.on_next_frame(window, move |this, _, cx| this.reveal_block(ix, cx));
        });
    }

    /// Scrolls to a place in the note's markdown unless it can be seen.
    pub(crate) fn bring_text_into_view(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some((point, line)) = self.note.read(cx).point_at_source(at) else { return };
        let view = self.note_scroll.bounds();
        if point.y >= view.top() && point.y + line <= view.bottom() {
            return;
        }
        // With some of what is written before it.
        let mut offset = self.note_scroll.offset();
        offset.y = (offset.y - (point.y - view.top() - view.size.height * 0.3)).min(px(0.));
        self.note_scroll.set_offset(offset);
        cx.notify();
    }

    fn reveal_block(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(bounds) = self.note.read(cx).block_bounds(ix) else { return };
        let view = self.note_scroll.bounds();
        let mut offset = self.note_scroll.offset();
        offset.y = (offset.y - (bounds.top() - view.top() - px(16.))).min(px(0.));
        self.note_scroll.set_offset(offset);
        cx.notify();
    }

    /// The panel of sub-pages and links; `beside` the note, or instead of it.
    fn render_relations(&self, beside: bool, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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

        let contents = if self.mode == Mode::Page { self.render_contents(beside, window, cx) } else { Vec::new() };
        if !contents.is_empty() {
            panel = panel.child(section("ON THIS PAGE", cx)).children(contents);
        }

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
        let visible = window.fully_visible_bounds();
        if visible != std::mem::replace(&mut self.last_visible, visible) && self.note.read(cx).is_focused(window) {
            self.note.update(cx, |note, _| note.request_reveal());
        }
        // Whatever moved this person's caret or selection also redraws.
        cx.defer_in(window, |this, window, cx| this.tell_cursor(window, cx));
        let header = self.render_header(window, cx).into_any_element();
        let relations = self.relations_shown(window);
        let body = if self.mode == Mode::Board {
            self.render_board(window, cx).into_any_element()
        } else if relations && ui::is_compact(window) {
            // No room for both: the panel takes the note's place until it is closed.
            h_flex().flex_1().min_h_0().child(self.render_relations(false, window, cx)).into_any_element()
        } else {
            let note = match self.mode {
                Mode::Source => self.render_source(window, cx).into_any_element(),
                _ => self.render_page(window, cx).into_any_element(),
            };
            h_flex()
                .flex_1()
                .min_h_0()
                .child(note)
                .when(relations, |this| this.child(self.render_relations(true, window, cx)))
                .into_any_element()
        };
        let comments = self.render_comments(window, cx);
        let body = match comments {
            Some(panel) if ui::is_compact(window) => v_flex()
                .flex_1()
                .min_h_0()
                .child(v_flex().flex_1().min_h_0().child(body))
                .child(panel)
                .into_any_element(),
            Some(panel) => h_flex()
                .flex_1()
                .min_h_0()
                .items_stretch()
                .child(v_flex().flex_1().min_w_0().child(body))
                .child(panel)
                .into_any_element(),
            None => body,
        };
        v_flex().size_full().child(header).child(body)
    }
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
    use super::{percent_decode, percent_encode, remap_selection};

    #[test]
    fn titles_survive_percent_encoding() {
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

/// A whiteboard note for an uploaded file: a picture or video shows, any
/// other file is a link.
fn board_card(info: &BlobInfo) -> String {
    let media = info.mime.starts_with("image/") || info.mime.starts_with("video/");
    if media { format!("![{}]({})", info.name, info.path()) } else { format!("[{}]({})", info.name, info.path()) }
}

/// Files dropped from the file manager anywhere on a page (title, margins,
/// the space below the note) go into the note, as if dropped on its text.
trait AcceptDroppedFiles: InteractiveElement + Sized {
    fn accept_dropped_files(self, cx: &mut Context<PageView>) -> Self {
        #[cfg(not(target_family = "wasm"))]
        let this = self.on_drop(cx.listener(|this: &mut PageView, paths: &ExternalPaths, window, cx| {
            let files = paths.paths().iter().cloned().filter_map(net::file_at).collect();
            this.upload(files, window, cx);
        }));
        #[cfg(target_family = "wasm")]
        let this = {
            let _ = cx;
            self
        };
        this
    }
}

impl<E: InteractiveElement> AcceptDroppedFiles for E {}
