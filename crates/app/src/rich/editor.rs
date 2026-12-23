//! A block editor that shows the note formatted while it is written: headings,
//! lists, to-dos, quotes, code and inline styles are edited in place, with
//! markdown shortcuts, a `/` menu, `@` for naming people and a toolbar over
//! selected text.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use clown_core::links::USER_SCHEME;
use clown_core::{Id, Viewer};
use clown_core::search::Query;
use clown_core::tasks::{DUE, due_in};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::embed::{Around, EmbedView, OpenLink};
use super::element::{BlockText, EditState, InlineMath, PeerMark, TextLayout, restyle};
use super::math::MathBlock;
use super::model::{self, BOLD, Block, CODE, ITALIC, Kind, MATH, Rich, STRIKE, Style, TINTS, UNDERLINE};
use crate::media::{self, Loaded, MediaKind};
use crate::ui;

type Lucide = gpui_kit::assets::IconName;

actions!(
    rich_editor,
    [
        MoveLeft,
        MoveRight,
        MoveUp,
        MoveDown,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        LineStart,
        LineEnd,
        SelectLineStart,
        SelectLineEnd,
        DocStart,
        DocEnd,
        SelectDocStart,
        SelectDocEnd,
        DeleteBack,
        DeleteForward,
        DeleteWordBack,
        DeleteWordForward,
        Newline,
        SoftNewline,
        Indent,
        Outdent,
        Cancel,
        SelectAll,
        ToggleBold,
        ToggleItalic,
        ToggleUnderline,
        ToggleStrike,
        ToggleCode,
        EditLink,
        CopyText,
        CutText,
        PasteText,
        UndoEdit,
        RedoEdit,
        Submit,
        AddComment,
    ]
);

const CONTEXT: &str = "RichEditor";

pub fn bind_keys(cx: &mut App) {
    let context = Some(CONTEXT);
    let mut bindings = vec![
        KeyBinding::new("left", MoveLeft, context),
        KeyBinding::new("right", MoveRight, context),
        KeyBinding::new("up", MoveUp, context),
        KeyBinding::new("down", MoveDown, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("shift-up", SelectUp, context),
        KeyBinding::new("shift-down", SelectDown, context),
        KeyBinding::new("home", LineStart, context),
        KeyBinding::new("end", LineEnd, context),
        KeyBinding::new("shift-home", SelectLineStart, context),
        KeyBinding::new("shift-end", SelectLineEnd, context),
        KeyBinding::new("backspace", DeleteBack, context),
        KeyBinding::new("shift-backspace", DeleteBack, context),
        KeyBinding::new("delete", DeleteForward, context),
        KeyBinding::new("enter", Newline, context),
        KeyBinding::new("shift-enter", SoftNewline, context),
        KeyBinding::new("tab", Indent, context),
        KeyBinding::new("shift-tab", Outdent, context),
        KeyBinding::new("escape", Cancel, context),
        KeyBinding::new("ctrl-y", RedoEdit, context),
    ];
    // Ctrl on Linux and Windows, Cmd on a Mac; a browser may be on either.
    macro_rules! with_ctrl_or_cmd {
        ($key:literal, $action:expr) => {
            bindings.push(KeyBinding::new(concat!("ctrl-", $key), $action, context));
            bindings.push(KeyBinding::new(concat!("cmd-", $key), $action, context));
        };
    }
    with_ctrl_or_cmd!("a", SelectAll);
    with_ctrl_or_cmd!("b", ToggleBold);
    with_ctrl_or_cmd!("i", ToggleItalic);
    with_ctrl_or_cmd!("u", ToggleUnderline);
    with_ctrl_or_cmd!("shift-s", ToggleStrike);
    with_ctrl_or_cmd!("e", ToggleCode);
    with_ctrl_or_cmd!("k", EditLink);
    with_ctrl_or_cmd!("c", CopyText);
    with_ctrl_or_cmd!("x", CutText);
    with_ctrl_or_cmd!("z", UndoEdit);
    with_ctrl_or_cmd!("enter", Submit);
    with_ctrl_or_cmd!("alt-m", AddComment);
    with_ctrl_or_cmd!("shift-z", RedoEdit);
    if cfg!(target_os = "macos") {
        bindings.extend([
            KeyBinding::new("alt-left", WordLeft, context),
            KeyBinding::new("alt-right", WordRight, context),
            KeyBinding::new("alt-shift-left", SelectWordLeft, context),
            KeyBinding::new("alt-shift-right", SelectWordRight, context),
            KeyBinding::new("cmd-left", LineStart, context),
            KeyBinding::new("cmd-right", LineEnd, context),
            KeyBinding::new("cmd-shift-left", SelectLineStart, context),
            KeyBinding::new("cmd-shift-right", SelectLineEnd, context),
            KeyBinding::new("cmd-up", DocStart, context),
            KeyBinding::new("cmd-down", DocEnd, context),
            KeyBinding::new("cmd-shift-up", SelectDocStart, context),
            KeyBinding::new("cmd-shift-down", SelectDocEnd, context),
            KeyBinding::new("alt-backspace", DeleteWordBack, context),
            KeyBinding::new("alt-delete", DeleteWordForward, context),
        ]);
    } else {
        bindings.extend([
            KeyBinding::new("ctrl-left", WordLeft, context),
            KeyBinding::new("ctrl-right", WordRight, context),
            KeyBinding::new("ctrl-shift-left", SelectWordLeft, context),
            KeyBinding::new("ctrl-shift-right", SelectWordRight, context),
            KeyBinding::new("ctrl-home", DocStart, context),
            KeyBinding::new("ctrl-end", DocEnd, context),
            KeyBinding::new("ctrl-shift-home", SelectDocStart, context),
            KeyBinding::new("ctrl-shift-end", SelectDocEnd, context),
            KeyBinding::new("ctrl-backspace", DeleteWordBack, context),
            KeyBinding::new("ctrl-delete", DeleteWordForward, context),
        ]);
    }
    // In the browser, pasting is left to the page's own paste event, which
    // needs no permission; reading the clipboard directly would ask for one.
    if !cfg!(target_family = "wasm") {
        bindings.push(KeyBinding::new("ctrl-v", PasteText, context));
        bindings.push(KeyBinding::new("cmd-v", PasteText, context));
        bindings.push(KeyBinding::new("shift-insert", PasteText, context));
    }
    cx.bind_keys(bindings);
}

pub enum RichEvent {
    /// The text changed here; [`RichEditor::markdown`] has the new note.
    Changed,
    Undo,
    Redo,
    OpenLink(String),
    /// "Link to page" was chosen in the `/` menu, or "Embed a page".
    PickPage { embed: bool },
    Blur,
    /// Up was pressed on the first line.
    ExitUp,
    /// The `/` menu asked for files to upload: pictures and videos, or any.
    Upload { media: bool },
    /// Files were dropped on the note (desktop).
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    DropFiles(Vec<std::path::PathBuf>),
    /// A picture was pasted.
    PasteImage(Arc<Image>),
    /// Ctrl+Enter (Cmd+Enter) in an editor that [`RichEditor::composes`].
    Submit,
    /// The selected text is to be commented on.
    Comment,
    /// A [`TextMark`] was clicked.
    PickMark(String),
    /// A due date is to be chosen for the to-do with the caret; see
    /// [`RichEditor::set_due`].
    PickDate,
}

/// A piece of the note shown on a tinted ground, given by its places in the
/// markdown.
pub struct TextMark {
    pub id: String,
    pub range: Range<usize>,
    /// Shown stronger, as the one being looked at.
    pub strong: bool,
}

/// What to show marked in a note just opened.
enum Found {
    Words(Query),
    /// The block with this id.
    Block(u64),
}

/// A [`TextMark`] placed in the blocks.
#[derive(Clone, PartialEq)]
struct Mark {
    id: String,
    start: Pos,
    end: Pos,
    strong: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Pos {
    pub block: usize,
    pub offset: usize,
}

/// Someone else's caret in the note, with places in its markdown: the caret
/// is at `head`, and what is between it and `anchor` is selected.
pub struct PeerCaret {
    pub name: SharedString,
    pub color: Hsla,
    /// Whether the name shows without pointing at the caret.
    pub named: bool,
    pub anchor: usize,
    pub head: usize,
}

/// A [`PeerCaret`] placed in the blocks.
#[derive(Clone, PartialEq)]
struct Peer {
    name: SharedString,
    color: Hsla,
    named: bool,
    anchor: Pos,
    head: Pos,
}

/// What to do with the caret when the whole text is replaced.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Caret {
    /// Keep it on the text it was on (an edit made elsewhere).
    Keep,
    /// Put it where the text changed (undo and redo).
    AtChange,
}

#[derive(Clone)]
enum MenuAction {
    Kind(Kind),
    LinkPage,
    EmbedPage,
    DueDate,
    /// Upload pictures and videos (`true`) or any file.
    Upload(bool),
    Mention(Viewer),
}

struct MenuItem {
    label: SharedString,
    hint: &'static str,
    /// None for a person, who is shown by their initials.
    icon: Option<Lucide>,
    action: MenuAction,
}

fn menu_items() -> Vec<MenuItem> {
    let item = |label: &'static str, hint, icon, action| MenuItem { label: label.into(), hint, icon: Some(icon), action };
    vec![
        item("Text", "Plain text", Lucide::Pilcrow, MenuAction::Kind(Kind::Paragraph)),
        item("Heading 1", "Largest heading", Lucide::Heading1, MenuAction::Kind(Kind::Heading(1))),
        item("Heading 2", "Medium heading", Lucide::Heading2, MenuAction::Kind(Kind::Heading(2))),
        item("Heading 3", "Small heading", Lucide::Heading3, MenuAction::Kind(Kind::Heading(3))),
        item("Heading 4", "Smaller heading", Lucide::Heading4, MenuAction::Kind(Kind::Heading(4))),
        item("Heading 5", "Smaller heading", Lucide::Heading5, MenuAction::Kind(Kind::Heading(5))),
        item("Heading 6", "Smallest heading", Lucide::Heading6, MenuAction::Kind(Kind::Heading(6))),
        item("Bulleted list", "A simple list", Lucide::List, MenuAction::Kind(Kind::Bullet)),
        item("Numbered list", "A list with numbers", Lucide::ListOrdered, MenuAction::Kind(Kind::Numbered(1))),
        item("To-do list", "Tasks to tick off", Lucide::ListTodo, MenuAction::Kind(Kind::Todo(false))),
        item("Due date", "A to-do with a date", Lucide::CalendarDays, MenuAction::DueDate),
        item("Code block", "Code with formatting kept", Lucide::SquareCode, MenuAction::Kind(Kind::Code(String::new()))),
        item("Quote", "A quotation", Lucide::TextQuote, MenuAction::Kind(Kind::Quote)),
        item("Formula", "Mathematics in LaTeX", Lucide::Sigma, MenuAction::Kind(Kind::Math)),
        item("Divider", "A line across the page", Lucide::Minus, MenuAction::Kind(Kind::Divider)),
        item("Link to page", "Link to another page", Lucide::FileText, MenuAction::LinkPage),
        item("Embed a page", "Show another page here", Lucide::FileInput, MenuAction::EmbedPage),
        item("Image or video", "Upload a picture or a video", Lucide::ImagePlus, MenuAction::Upload(true)),
        item("File", "Upload a file to download", Lucide::Paperclip, MenuAction::Upload(false)),
    ]
}

/// The `/` menu while it is open: on which block, where its `/` is, and
/// which of the matching items is chosen. Or the list of people an `@` opens.
struct Menu {
    block_id: u64,
    slash: usize,
    selected: usize,
    people: Option<Vec<Viewer>>,
}

pub struct RichEditor {
    focus: FocusHandle,
    blocks: Vec<Block>,
    ids: Vec<u64>,
    next_id: u64,
    anchor: Pos,
    head: Pos,
    /// Where Up and Down aim, across rows of different lengths.
    goal_x: Option<Pixels>,
    /// Text being composed by an input method, in the caret's block.
    marked: Option<Range<usize>>,
    /// The style the next typed text gets, after a toolbar or shortcut
    /// toggle with nothing selected.
    pending: Option<Style>,
    layouts: HashMap<u64, (Bounds<Pixels>, Rc<TextLayout>)>,
    selecting: bool,
    /// What a double or triple click selected, while its drag goes on:
    /// the selection then grows by whole words or blocks from it.
    drag_unit: Option<DragUnit>,
    /// Whether the caret moved in a way that should bring it into view.
    reveal: bool,
    menu: Option<Menu>,
    /// Keeps the chosen `/` menu item in view.
    menu_scroll: ScrollHandle,
    kinds_open: bool,
    /// Whether the toolbar's colour choices are open.
    tints_open: bool,
    read_only: bool,
    markdown: String,
    starts: Vec<usize>,
    peers: Vec<Peer>,
    marks: Vec<Mark>,
    /// What the person came here for, shown marked until the note is clicked
    /// or written in.
    found: Option<Found>,
    /// Whether text can be commented on.
    can_comment: bool,
    /// Whether this is for writing something short that is then sent, such
    /// as a comment: Ctrl+Enter sends it, and there is no `/` menu.
    pub composes: bool,
    /// The text shown in an empty note before it is written in.
    pub empty_text: SharedString,
    /// The page whose note this is, which is not shown in itself.
    pub page: Option<Id>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<RichEvent> for RichEditor {}

impl Focusable for RichEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn prev_boundary(text: &str, offset: usize) -> usize {
    text[..offset].char_indices().next_back().map_or(0, |(i, _)| i)
}

fn next_boundary(text: &str, offset: usize) -> usize {
    text[offset..].chars().next().map_or(offset, |c| offset + c.len_utf8())
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The word at `offset` (or before it, at the end of the text), the run of
/// spaces there, or the single other character there.
fn word_at(text: &str, offset: usize) -> Range<usize> {
    let offset = offset.min(text.len());
    let at = if offset == text.len() { prev_boundary(text, offset) } else { offset };
    let Some(c) = text[at..].chars().next() else { return offset..offset };
    let same: fn(char) -> bool = if is_word(c) {
        is_word
    } else if c.is_whitespace() && c != '\n' {
        |c| c.is_whitespace() && c != '\n'
    } else {
        return at..at + c.len_utf8();
    };
    let mut start = at;
    while start > 0 && text[..start].chars().next_back().is_some_and(same) {
        start = prev_boundary(text, start);
    }
    let mut end = at;
    while end < text.len() && text[end..].chars().next().is_some_and(same) {
        end = next_boundary(text, end);
    }
    start..end
}

/// The words or blocks a double or triple click selected; see
/// `RichEditor::drag_unit`.
#[derive(Clone, Copy)]
struct DragUnit {
    start: Pos,
    end: Pos,
    blocks: bool,
}

fn word_start(text: &str, offset: usize) -> usize {
    let mut at = offset;
    // Spaces, then the word before them.
    while at > 0 && text[..at].chars().next_back().is_some_and(|c| !is_word(c)) {
        at = prev_boundary(text, at);
    }
    while at > 0 && text[..at].chars().next_back().is_some_and(is_word) {
        at = prev_boundary(text, at);
    }
    at
}

fn word_end(text: &str, offset: usize) -> usize {
    let mut at = offset;
    while at < text.len() && text[at..].chars().next().is_some_and(|c| !is_word(c)) {
        at = next_boundary(text, at);
    }
    while at < text.len() && text[at..].chars().next().is_some_and(is_word) {
        at = next_boundary(text, at);
    }
    at
}

fn to_utf16(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].encode_utf16().count()
}

fn from_utf16(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        if units >= offset {
            return i;
        }
        units += c.len_utf16();
    }
    text.len()
}

/// Sizes of a block's text, in rems: font size, line height.
fn text_metrics(kind: &Kind) -> (f32, f32) {
    // Headings follow AFFiNE's scale, measured against body text of the
    // same size: its levels are close together (h3 is almost h2).
    match kind {
        Kind::Heading(1) => (1.7, 2.25),
        Kind::Heading(2) => (1.5, 2.0),
        Kind::Heading(3) => (1.45, 1.875),
        Kind::Heading(4) => (1.25, 1.75),
        Kind::Heading(5) => (1.125, 1.625),
        Kind::Heading(_) => (1.0, 1.625),
        Kind::Code(_) | Kind::Raw | Kind::Math => (0.875, 1.375),
        _ => (1.0, 1.625),
    }
}

/// The text of a block as runs of fonts and colours.
fn text_runs(block: &Block, editing_raw: bool, cx: &App) -> Vec<TextRun> {
    let theme = cx.theme();
    let mono = matches!(block.kind, Kind::Code(_) | Kind::Math) || (block.kind == Kind::Raw && editing_raw);
    let base_family = if mono { theme.mono_font_family.clone() } else { theme.font_family.clone() };
    // Semibold, as AFFiNE has them: bold Inter is heavy at these sizes.
    let base_weight = match block.kind {
        Kind::Heading(_) => FontWeight::SEMIBOLD,
        _ => FontWeight::NORMAL,
    };
    let done = block.kind == Kind::Todo(true);
    let base_color = match block.kind {
        _ if done => theme.muted_foreground,
        Kind::Heading(6) => theme.muted_foreground,
        _ => theme.foreground,
    };
    let mut runs = Vec::new();
    for (range, style) in block.text.runs() {
        let code = style.has(CODE) && !block.kind.is_verbatim();
        // A formula shown as its LaTeX, while the caret is in it.
        let math = style.has(MATH) && !block.kind.is_verbatim();
        let family = if code || math { theme.mono_font_family.clone() } else { base_family.clone() };
        // Bold text is semibold, and bold in a heading, which already is, bolder still.
        let weight = match (style.has(BOLD), base_weight >= FontWeight::SEMIBOLD) {
            (true, true) => FontWeight::BOLD,
            (true, false) => FontWeight::SEMIBOLD,
            (false, _) => base_weight,
        };
        let mention = style.link.as_deref().is_some_and(names_someone);
        let color = if style.link.is_some() { theme.link } else { base_color };
        let tinted = (style.color != 0).then(|| crate::theme::tint_text(style.color, cx));
        let color = tinted.unwrap_or(color);
        let font = Font {
            weight,
            style: if style.has(ITALIC) { FontStyle::Italic } else { FontStyle::Normal },
            ..font(family)
        };
        runs.push(TextRun {
            len: range.len(),
            font,
            color: if code && tinted.is_none() { theme.red } else { color },
            background_color: if style.highlight != 0 {
                Some(crate::theme::tint_back(style.highlight, cx))
            } else {
                (code || math).then_some(theme.muted).or(mention.then(|| theme.link.opacity(0.12)))
            },
            underline: (style.has(UNDERLINE) || (style.link.is_some() && !mention)).then(|| UnderlineStyle {
                thickness: px(1.),
                color: Some(color.opacity(if style.link.is_some() { 0.6 } else { 1. })),
                wavy: false,
            }),
            strikethrough: (style.has(STRIKE) || done)
                .then(|| StrikethroughStyle { thickness: px(1.), color: Some(color) }),
        });
    }
    if runs.is_empty() {
        runs.push(TextRun {
            len: 0,
            font: Font { weight: base_weight, ..font(base_family) },
            color: base_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    if let Some((range, date)) = due_of(block) {
        let color = if !done && date < crate::ui::today() { theme.danger } else { theme.muted_foreground };
        restyle(&mut runs, range, |run| TextRun {
            color,
            background_color: Some(color.opacity(0.14)),
            underline: None,
            ..run
        });
    }
    runs
}

fn placeholder_for(kind: &Kind) -> &'static str {
    match kind {
        Kind::Heading(1) => "Heading 1",
        Kind::Heading(2) => "Heading 2",
        Kind::Heading(3) => "Heading 3",
        Kind::Heading(_) => "Heading",
        Kind::Bullet | Kind::Numbered(_) => "List",
        Kind::Todo(_) => "To-do",
        Kind::Quote => "Quote",
        Kind::Code(_) => "Code",
        Kind::Math => "A formula in LaTeX, like E = mc^2",
        _ => "Type '/' for commands",
    }
}

/// The number each numbered item shows, counting on from the first item of
/// its list.
fn numbers(blocks: &[Block]) -> Vec<Option<u32>> {
    let mut counters: Vec<Option<u32>> = Vec::new();
    blocks
        .iter()
        .map(|block| {
            if !block.kind.is_list() {
                counters.clear();
                return None;
            }
            let depth = block.indent as usize;
            counters.resize(depth + 1, None);
            counters.truncate(depth + 1);
            match block.kind {
                Kind::Numbered(own) => {
                    let n = counters[depth].map_or(own, |previous| previous + 1);
                    counters[depth] = Some(n);
                    Some(n)
                }
                _ => {
                    counters[depth] = None;
                    None
                }
            }
        })
        .collect()
}

/// Starts loading the pictures among `blocks`.
fn load_media(blocks: &[Block], cx: &mut App) {
    for block in blocks {
        if let Kind::Media { url, .. } = &block.kind
            && media::kind_of(url) == MediaKind::Image
        {
            media::image(url, cx);
        }
    }
}

/// A picture as it has loaded, or a card for a video or another file.
fn media_view(url: &str, alt: &str, key: ElementId, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let name = if alt.trim().is_empty() { media::file_name(url) } else { alt.to_owned() };
    let kind = media::kind_of(url);
    if kind == MediaKind::Image {
        let placeholder = |text: String| {
            div()
                .w_full()
                .h(rems(6.))
                .rounded(rems(0.5))
                .bg(theme.muted)
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .text_size(rems(0.8125))
                .text_color(theme.muted_foreground)
                .child(Icon::new(Lucide::Image).small())
                .child(text)
                .into_any_element()
        };
        return match media::peek(url, cx) {
            Some(Loaded::Ready { image, width, height }) => div()
                .w_full()
                .max_w(px(width))
                .aspect_ratio(width / height)
                .rounded(rems(0.5))
                .overflow_hidden()
                .child(img(ImageSource::Image(image)).size_full().object_fit(ObjectFit::Contain))
                .into_any_element(),
            Some(Loaded::Failed) => placeholder(format!("{name} could not be loaded")),
            _ => placeholder("Loading…".to_owned()),
        };
    }
    let (icon, what) = match kind {
        MediaKind::Video => (Lucide::Film, "Video · opens in a player"),
        MediaKind::Audio => (Lucide::Music, "Audio · opens in a player"),
        _ => (Lucide::Paperclip, "File · opens or downloads"),
    };
    let open_icon = if kind == MediaKind::File { Lucide::Download } else { Lucide::Play };
    let url = url.to_owned();
    h_flex()
        .w_full()
        .max_w(rems(28.))
        .gap_3()
        .px_3()
        .py_2()
        .rounded(rems(0.5))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            div()
                .size(rems(2.25))
                .flex_shrink_0()
                .rounded(rems(0.375))
                .bg(theme.muted)
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).small()),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_size(rems(0.875)).truncate().child(name))
                .child(div().text_size(rems(0.75)).text_color(theme.muted_foreground).child(what)),
        )
        .child(
            div()
                .id(key)
                .flex_shrink_0()
                .size(rems(2.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .bg(theme.primary)
                .text_color(theme.primary_foreground)
                .child(Icon::new(open_icon).small())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    media::open(&url, cx);
                }),
        )
        .into_any_element()
}

/// One block, laid out with its marker and spacing. `text` is its text
/// element, or `None` where the block has no text to edit in place.
/// Space above and below a paragraph or a list item: AFFiNE's rhythm, a
/// little over two lines of body text per item.
const ITEM_PAD: f32 = 0.25;

fn block_row(block: &Block, number: Option<u32>, text: Option<AnyElement>, raw_id: ElementId, around: &Around, cx: &App) -> Div {
    let theme = cx.theme();
    let indent = rems(1.5 * block.indent as f32);
    let (_, line) = text_metrics(&block.kind);
    let marker_box = || div().flex_shrink_0().w(rems(1.5)).h(rems(line)).flex().items_center().justify_center();
    let row = h_flex().w_full().items_start().pl(indent);
    match &block.kind {
        Kind::Heading(level) => {
            // As in AFFiNE, a minor heading stands apart from what follows it.
            let (top, bottom) = match level {
                1 => (1.0, 0.125),
                2 => (0.75, 0.25),
                _ => (0.5, 0.375),
            };
            row.pt(rems(top)).pb(rems(bottom)).children(text)
        }
        Kind::Bullet => {
            let dot = ["•", "◦", "▪"][block.indent as usize % 3];
            row.py(rems(ITEM_PAD)).child(marker_box().text_color(theme.foreground).child(dot)).children(text)
        }
        Kind::Numbered(_) => row
            .py(rems(ITEM_PAD))
            .child(marker_box().text_color(theme.muted_foreground).child(format!("{}.", number.unwrap_or(1))))
            .children(text),
        Kind::Todo(done) => {
            let check = div()
                .id("todo-box")
                .size(rems(1.))
                .rounded(rems(0.25))
                .border_1()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(*done, |this| {
                    this.bg(theme.primary)
                        .border_color(theme.primary)
                        .text_color(theme.primary_foreground)
                        .child(Icon::new(Lucide::Check).size(rems(0.75)))
                })
                .when(!*done, |this| this.border_color(theme.muted_foreground));
            row.py(rems(ITEM_PAD)).child(marker_box().child(check)).children(text)
        }
        Kind::Quote => row.py(rems(0.25)).child(
            div().w_full().pl(rems(0.875)).border_l(px(3.)).border_color(theme.border).children(text),
        ),
        Kind::Code(language) => row.py(rems(0.25)).child(
            v_flex()
                .w_full()
                .px(rems(1.))
                .py(rems(0.75))
                .rounded(rems(0.5))
                .bg(theme.muted)
                .when(!language.is_empty(), |this| {
                    this.child(div().text_size(rems(0.75)).text_color(theme.muted_foreground).child(language.clone()))
                })
                .children(text),
        ),
        Kind::Divider => row.py(rems(0.75)).child(div().w_full().h(px(1.)).bg(theme.border)),
        // The block's own id names the card's button.
        Kind::Media { url, alt } => row.py(rems(0.375)).child(media_view(url, alt, raw_id, cx)),
        Kind::Embed { url, alt } => row.py(rems(0.375)).child(EmbedView::new(raw_id, url, alt, around)),
        Kind::Raw => row.py(rems(0.25)).child(match text {
            Some(text) => div().w_full().px(rems(0.5)).rounded(rems(0.25)).bg(theme.muted).child(text).into_any_element(),
            None => TextView::markdown(raw_id, block.text.text.clone()).selectable(false).w_full().into_any_element(),
        }),
        Kind::Math => match text {
            // Its LaTeX while it is edited, drawn below.
            Some(text) => row.py(rems(0.25)).child(
                v_flex()
                    .w_full()
                    .rounded(rems(0.5))
                    .bg(theme.muted)
                    .child(div().px(rems(0.75)).py(rems(0.5)).child(text))
                    .child(div().border_t_1().border_color(theme.border).child(MathBlock::new(block.text.text.clone()))),
            ),
            None => row.py(rems(0.25)).child(MathBlock::new(block.text.text.clone())),
        },
        Kind::Paragraph => row.py(rems(ITEM_PAD)).children(text),
    }
}

/// The formulas in a block's text, drawn but for one the caret is at.
fn inline_math(block: &Block, caret: Option<usize>, cx: &App) -> InlineMath {
    let mut formulas = Vec::new();
    if !block.kind.is_verbatim() {
        let mut start = None;
        let styles = &block.text.styles;
        for i in 0..=styles.len() {
            let inside = styles.get(i).is_some_and(|style| style.has(MATH));
            match (inside, start) {
                (true, None) => start = Some(i),
                (false, Some(from)) => {
                    // Shown as LaTeX while the caret is at it.
                    let editing = caret.is_some_and(|caret| from <= caret && caret <= i);
                    formulas.push((from..i, !editing));
                    start = None;
                }
                _ => {}
            }
        }
    }
    let theme = cx.theme();
    let base = if matches!(block.kind, Kind::Todo(true) | Kind::Heading(6)) { theme.muted_foreground } else { theme.foreground };
    InlineMath { formulas, color: base, error_color: theme.red, source_background: theme.muted }
}

/// Where a to-do gives its due date, and which.
fn due_of(block: &Block) -> Option<(Range<usize>, String)> {
    let first_line = block.text.text.split('\n').next().filter(|_| matches!(block.kind, Kind::Todo(_)))?;
    due_in(first_line)
}

/// What a block's text shows instead of what it says: the names people go by
/// now, where it names them by others, and a due date in a few letters.
fn shown_instead(block: &Block, cx: &App) -> Vec<(Range<usize>, SharedString)> {
    let mut instead = new_names(block, cx);
    if let Some((range, date)) = due_of(block) {
        instead.push((range, format!("\u{a0}{}\u{a0}", crate::ui::short_date(&date, &crate::ui::today())).into()));
        instead.sort_by_key(|(range, _)| range.start);
    }
    instead
}

/// Where a block's text names people by names they do not go by any more,
/// and the ones they do.
fn new_names(block: &Block, cx: &App) -> Vec<(Range<usize>, SharedString)> {
    if block.kind.is_verbatim() {
        return Vec::new();
    }
    let name = |(range, style): (Range<usize>, &Style)| {
        let name = format!("@{}", crate::people::name(style.link.as_ref()?.strip_prefix(USER_SCHEME)?, cx)?);
        // A name formatted in parts stays as it was written.
        let whole = block.text.link_at(range.start).is_some_and(|(link, _)| link == range);
        (whole && block.text.text[range.clone()] != name).then(|| (range, name.into()))
    };
    block.text.runs().into_iter().filter_map(name).collect()
}

fn names_someone(link: &str) -> bool {
    link.starts_with(USER_SCHEME)
}

/// Whether a block is shown formatted whole, its source only while edited.
fn shown_whole(kind: &Kind) -> bool {
    matches!(kind, Kind::Raw | Kind::Math)
}

fn static_text(block: &Block, cx: &App) -> AnyElement {
    let (size, line) = text_metrics(&block.kind);
    BlockText::new(block.text.text.clone().into(), text_runs(block, false, cx), rems(size), rems(line))
        .math(inline_math(block, None, cx))
        .names(shown_instead(block, cx))
        .into_any_element()
}

/// A note shown formatted, as the editor would show it, without editing.
/// A heading of a note: the index of its block, its level (1 to 6) and its
/// text as shown, without markdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heading {
    pub block: usize,
    pub level: u8,
    pub text: String,
}

/// The headings among `blocks`, in order; empty ones are left out. Block
/// indices are those of the blocks as laid out, so they find their bounds.
pub fn headings_of(blocks: &[Block]) -> Vec<Heading> {
    blocks
        .iter()
        .enumerate()
        .filter_map(|(block, b)| match b.kind {
            Kind::Heading(level) => Some(Heading { block, level, text: b.text.text.trim().to_owned() }),
            _ => None,
        })
        .filter(|heading| !heading.text.is_empty())
        .collect()
}

pub fn render_static(markdown: &str, around: &Around, cx: &mut App) -> AnyElement {
    static_blocks(&model::parse(markdown), around, cx)
}

pub(super) fn static_blocks(blocks: &[Block], around: &Around, cx: &mut App) -> AnyElement {
    load_media(blocks, cx);
    let numbers = numbers(blocks);
    let mut column = v_flex().w_full();
    for (ix, block) in blocks.iter().enumerate() {
        let text = block.kind.has_text().then(|| static_text(block, cx)).filter(|_| !shown_whole(&block.kind));
        column = column.child(block_row(block, numbers[ix], text, ("raw", ix).into(), around, cx));
    }
    column.into_any_element()
}

impl RichEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let _subscriptions = vec![cx.on_blur(&focus, window, |this, _, cx| {
            this.selecting = false;
            this.menu = None;
            this.kinds_open = false;
            this.tints_open = false;
            cx.emit(RichEvent::Blur);
            cx.notify();
        })];
        let mut this = Self {
            focus,
            blocks: Vec::new(),
            ids: Vec::new(),
            next_id: 1,
            anchor: Pos::default(),
            head: Pos::default(),
            goal_x: None,
            marked: None,
            pending: None,
            layouts: HashMap::new(),
            selecting: false,
            drag_unit: None,
            reveal: false,
            menu: None,
            menu_scroll: ScrollHandle::new(),
            kinds_open: false,
            tints_open: false,
            read_only: false,
            markdown: String::new(),
            starts: Vec::new(),
            peers: Vec::new(),
            marks: Vec::new(),
            found: None,
            can_comment: false,
            composes: false,
            empty_text: "Type '/' for commands".into(),
            page: None,
            _subscriptions,
        };
        this.replace_blocks(Vec::new());
        this
    }

    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        self.read_only = read_only;
        cx.notify();
    }

    pub fn markdown(&self) -> &str {
        &self.markdown
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
    }

    /// The note's headings, for a table of contents: see [`headings_of`].
    pub fn headings(&self) -> Vec<Heading> {
        headings_of(&self.blocks)
    }

    /// Where the text of block `ix` was drawn last, in window coordinates.
    pub fn block_bounds(&self, ix: usize) -> Option<Bounds<Pixels>> {
        self.layout_of(ix).map(|(bounds, _)| *bounds)
    }

    pub(crate) fn record_layout(&mut self, id: u64, bounds: Bounds<Pixels>, layout: Rc<TextLayout>) {
        self.layouts.insert(id, (bounds, layout));
    }

    fn replace_blocks(&mut self, mut blocks: Vec<Block>) {
        if blocks.is_empty() {
            blocks.push(Block::paragraph());
        }
        self.ids = blocks.iter().map(|_| self.fresh_id()).collect();
        self.blocks = blocks;
        self.layouts.clear();
        self.menu = None;
    }

    fn fresh_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn insert_block(&mut self, ix: usize, block: Block) {
        let id = self.fresh_id();
        self.blocks.insert(ix, block);
        self.ids.insert(ix, id);
    }

    fn remove_block(&mut self, ix: usize) -> Block {
        self.ids.remove(ix);
        let block = self.blocks.remove(ix);
        if self.blocks.is_empty() {
            self.insert_block(0, Block::paragraph());
        }
        block
    }

    fn touch(&mut self, ix: usize) {
        if let Some(block) = self.blocks.get_mut(ix) {
            block.source = None;
        }
    }

    /// Replaces the whole note, as when it changed somewhere else.
    pub fn set_markdown(&mut self, text: &str, caret: Caret, cx: &mut Context<Self>) {
        if text == self.markdown {
            return;
        }
        let old_blocks = std::mem::take(&mut self.blocks);
        let old_starts = std::mem::take(&mut self.starts);
        let old_text = std::mem::replace(&mut self.markdown, text.to_owned());
        let blocks = model::parse(text);
        let (_, starts) = model::serialize_with_starts(&blocks);
        self.replace_blocks(blocks);
        self.starts = starts;
        if self.starts.len() < self.blocks.len() {
            self.starts.resize(self.blocks.len(), text.len());
        }

        match caret {
            Caret::Keep => {
                let head = self.map_pos(self.head, &old_blocks, &old_starts, &old_text, text);
                let anchor = self.map_pos(self.anchor, &old_blocks, &old_starts, &old_text, text);
                self.head = head;
                self.anchor = anchor;
            }
            Caret::AtChange => {
                let head = self.change_pos(&old_text, text);
                self.head = head;
                self.anchor = head;
            }
        }
        self.marked = None;
        self.pending = None;
        cx.notify();
    }

    /// Where `pos` in the old blocks is in the new ones.
    fn map_pos(&self, pos: Pos, old_blocks: &[Block], old_starts: &[usize], old: &str, new: &str) -> Pos {
        let Some(old_block) = old_blocks.get(pos.block) else { return self.clamp(Pos::default()) };
        let start = old_starts.get(pos.block).copied().unwrap_or(0);
        let moved = crate::page::remap_selection(start..start, old, new).start;
        let block = self.block_at_source(moved);
        let new_text = &self.blocks[block].text.text;
        let old_text = &old_block.text.text;
        let offset = map_offset(pos.offset, old_text, new_text);
        self.clamp(Pos { block, offset })
    }

    /// The block whose markdown holds `offset`.
    pub fn block_at_source(&self, offset: usize) -> usize {
        self.starts.iter().rposition(|start| *start <= offset).unwrap_or(0).min(self.blocks.len() - 1)
    }

    /// The markdown of block `ix` and where it starts in the note's.
    fn block_source(&self, ix: usize) -> (usize, &str) {
        let len = self.markdown.len();
        let start = self.starts.get(ix).copied().unwrap_or(0).min(len);
        let end = self.starts.get(ix + 1).copied().unwrap_or(len).clamp(start, len);
        (start, self.markdown.get(start..end).unwrap_or_default().trim_end_matches('\n'))
    }

    fn pos_to_source(&self, pos: Pos) -> usize {
        let (start, source) = self.block_source(pos.block);
        start + self.blocks.get(pos.block).map_or(0, |block| model::visible_in_block(block, source, pos.offset))
    }

    fn pos_at_source(&self, at: usize) -> Pos {
        let block = self.block_at_source(at);
        let (start, source) = self.block_source(block);
        let offset = model::source_to_visible(&self.blocks[block], source, at.saturating_sub(start));
        self.clamp(Pos { block, offset })
    }

    /// Where the selection's anchor and the caret are in the markdown.
    pub fn source_selection(&self) -> (usize, usize) {
        (self.pos_to_source(self.anchor), self.pos_to_source(self.head))
    }

    /// Sets which pieces are shown tinted. To be called again whenever the
    /// note changes.
    pub fn set_marks(&mut self, marks: Vec<TextMark>, cx: &mut Context<Self>) {
        let marks: Vec<Mark> = marks
            .into_iter()
            .map(|mark| Mark {
                start: self.pos_at_source(mark.range.start),
                end: self.pos_at_source(mark.range.end),
                id: mark.id,
                strong: mark.strong,
            })
            .collect();
        if marks != self.marks {
            self.marks = marks;
            cx.notify();
        }
    }

    /// Marks the words of a search.
    pub fn mark_words(&mut self, query: Query, cx: &mut Context<Self>) {
        self.found = Some(Found::Words(query));
        cx.notify();
    }

    /// Marks the block at a place in the markdown.
    pub fn mark_block(&mut self, at: usize, cx: &mut Context<Self>) {
        self.found = Some(Found::Block(self.ids[self.block_at_source(at)]));
        cx.notify();
    }

    /// Where a place in the markdown was drawn last, in window coordinates,
    /// and how high its line is.
    pub fn point_at_source(&self, at: usize) -> Option<(Point<Pixels>, Pixels)> {
        let pos = self.pos_at_source(at);
        // A table or a formula has no text of its own: it is below the text
        // before it.
        self.caret_point(pos).or_else(|| {
            let bounds = (0..pos.block).rev().find_map(|ix| self.block_bounds(ix))?;
            Some((bounds.bottom_left(), px(24.)))
        })
    }

    pub fn set_can_comment(&mut self, can: bool, cx: &mut Context<Self>) {
        self.can_comment = can;
        cx.notify();
    }

    /// Sets who else writes here and where. To be called again whenever the
    /// note changes.
    pub fn set_peers(&mut self, peers: Vec<PeerCaret>, cx: &mut Context<Self>) {
        let peers: Vec<Peer> = peers
            .into_iter()
            .map(|peer| Peer {
                anchor: self.pos_at_source(peer.anchor),
                head: self.pos_at_source(peer.head),
                name: peer.name,
                color: peer.color,
                named: peer.named,
            })
            .collect();
        if peers != self.peers {
            self.peers = peers;
            cx.notify();
        }
    }

    fn change_pos(&self, old: &str, new: &str) -> Pos {
        let prefix = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
        let suffix = old
            .bytes()
            .rev()
            .zip(new.bytes().rev())
            .take(old.len().min(new.len()) - prefix)
            .take_while(|(a, b)| a == b)
            .count();
        let end = new.len() - suffix;
        let block = self.block_at_source(end.max(prefix));
        let text = &self.blocks[block].text;
        // Roughly where in the block the change ends.
        let start = self.starts[block];
        let mut offset = text.len();
        for candidate in 0..=text.len() {
            if !text.text.is_char_boundary(candidate) {
                continue;
            }
            if start + model::visible_to_source(text, candidate) >= end {
                offset = candidate;
                break;
            }
        }
        self.clamp(Pos { block, offset })
    }

    fn clamp(&self, pos: Pos) -> Pos {
        let block = pos.block.min(self.blocks.len() - 1);
        let text = &self.blocks[block].text.text;
        let mut offset = pos.offset.min(text.len());
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        Pos { block, offset }
    }

    /// Writes the note out after a change made here.
    fn commit(&mut self, cx: &mut Context<Self>) {
        // Numbers follow from the first item of each list.
        let shown = numbers(&self.blocks);
        for (block, number) in self.blocks.iter_mut().zip(shown) {
            if let (Kind::Numbered(n), Some(number)) = (&mut block.kind, number)
                && block.source.is_none()
            {
                *n = number;
            }
        }
        let (markdown, starts) = model::serialize_with_starts(&self.blocks);
        self.starts = starts;
        if markdown != self.markdown {
            self.markdown = markdown;
            self.found = None;
            cx.emit(RichEvent::Changed);
        }
        self.update_menu();
        self.reveal = true;
        cx.notify();
    }

    /// Asks for the caret to be brought into view again, e.g. after the
    /// window got shorter because an on-screen keyboard appeared.
    pub fn request_reveal(&mut self) {
        self.reveal = true;
    }

    /// Where the caret is in the window, if it moved since this was last asked.
    pub fn take_reveal(&mut self) -> Option<Bounds<Pixels>> {
        if !std::mem::take(&mut self.reveal) {
            return None;
        }
        let (at, height) = self.caret_point(self.head)?;
        Some(Bounds::new(at, size(px(2.), height)))
    }

    pub fn focus_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_caret(Pos::default(), false);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub fn focus_end(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let last = self.blocks.len() - 1;
        let end = Pos { block: last, offset: self.blocks[last].text.len() };
        self.set_caret(end, false);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Adds an empty paragraph after the last block, unless the last one is
    /// already empty, and puts the caret in it.
    pub fn focus_new_block_at_end(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.blocks.last().is_some_and(Block::is_empty_paragraph) {
            let at = self.blocks.len();
            self.insert_block(at, Block::paragraph());
        }
        self.focus_end(window, cx);
    }

    // ---- Selection ----

    fn ordered(&self) -> (Pos, Pos) {
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }

    /// The word, or with `blocks` the whole block, at `pos`.
    fn unit_at(&self, pos: Pos, blocks: bool) -> (Pos, Pos) {
        let block = pos.block;
        let text = &self.blocks[block].text.text;
        let range = if blocks { 0..self.blocks[block].text.len() } else { word_at(text, pos.offset) };
        (Pos { block, offset: range.start }, Pos { block, offset: range.end })
    }

    fn has_selection(&self) -> bool {
        self.anchor != self.head
    }

    fn set_caret(&mut self, pos: Pos, select: bool) {
        let pos = self.clamp(pos);
        self.head = pos;
        if !select {
            self.anchor = pos;
        }
        self.marked = None;
        self.pending = None;
        self.kinds_open = false;
        self.tints_open = false;
    }

    fn move_to(&mut self, pos: Pos, select: bool, window: &Window, cx: &mut Context<Self>) {
        self.set_caret(pos, select);
        self.reveal = !self.selecting;
        self.goal_x = None;
        self.update_menu();
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    /// The selected part of a block, or `None` if it has none.
    fn selected_in(&self, ix: usize) -> Option<Range<usize>> {
        self.part_between(self.anchor, self.head, ix)
    }

    /// The part of a block between two places, in either order.
    fn part_between(&self, a: Pos, b: Pos, ix: usize) -> Option<Range<usize>> {
        let (start, end) = (a.min(b), a.max(b));
        if start == end || ix < start.block || ix > end.block {
            return None;
        }
        let len = self.blocks[ix].text.len();
        let from = if ix == start.block { start.offset } else { 0 };
        let to = if ix == end.block { end.offset } else { len };
        Some(from..to)
    }

    fn text_block(&self, ix: usize) -> bool {
        self.blocks.get(ix).is_some_and(|block| block.kind.has_text())
    }

    fn left_of(&self, pos: Pos, word: bool) -> Pos {
        let text = &self.blocks[pos.block].text.text;
        if pos.offset > 0 {
            let offset = if word { word_start(text, pos.offset) } else { prev_boundary(text, pos.offset) };
            return Pos { block: pos.block, offset };
        }
        if pos.block == 0 {
            return pos;
        }
        Pos { block: pos.block - 1, offset: self.blocks[pos.block - 1].text.len() }
    }

    fn right_of(&self, pos: Pos, word: bool) -> Pos {
        let text = &self.blocks[pos.block].text.text;
        if pos.offset < text.len() {
            let offset = if word { word_end(text, pos.offset) } else { next_boundary(text, pos.offset) };
            return Pos { block: pos.block, offset };
        }
        if pos.block + 1 >= self.blocks.len() {
            return pos;
        }
        Pos { block: pos.block + 1, offset: 0 }
    }

    fn layout_of(&self, ix: usize) -> Option<&(Bounds<Pixels>, Rc<TextLayout>)> {
        self.layouts.get(self.ids.get(ix)?)
    }

    /// Where the caret is on screen: the top left of its row, and the row's height.
    fn caret_point(&self, pos: Pos) -> Option<(Point<Pixels>, Pixels)> {
        let (bounds, layout) = self.layout_of(pos.block)?;
        let at = layout.position(pos.offset);
        Some((bounds.origin + at, layout.line_height))
    }

    /// One row up or down, keeping to the column the caret started in.
    fn vertical(&mut self, pos: Pos, down: bool) -> Option<Pos> {
        let Some((bounds, layout)) = self.layout_of(pos.block).cloned() else {
            let next = if down { pos.block + 1 } else { pos.block.checked_sub(1)? };
            let block = self.blocks.get(next)?;
            return Some(Pos { block: next, offset: if down { 0 } else { block.text.len() } });
        };
        let at = layout.position(pos.offset);
        let x = *self.goal_x.get_or_insert(bounds.origin.x + at.x);
        let lh = layout.line_height;
        let y = if down { at.y + lh * 1.5 } else { at.y - lh * 0.5 };
        if y >= px(0.) && y < layout.height() {
            return Some(Pos { block: pos.block, offset: layout.index_for(point(x - bounds.origin.x, y)) });
        }
        let next = if down { pos.block + 1 } else { pos.block.checked_sub(1)? };
        let block = self.blocks.get(next)?;
        Some(match self.layout_of(next) {
            Some((bounds, layout)) => {
                let y = if down { layout.line_height * 0.5 } else { layout.height() - layout.line_height * 0.5 };
                Pos { block: next, offset: layout.index_for(point(x - bounds.origin.x, y)) }
            }
            None => Pos { block: next, offset: if down { 0 } else { block.text.len() } },
        })
    }

    fn row_edge(&self, pos: Pos, end: bool) -> Pos {
        let Some((_, layout)) = self.layout_of(pos.block) else {
            return Pos { block: pos.block, offset: if end { self.blocks[pos.block].text.len() } else { 0 } };
        };
        let at = layout.position(pos.offset);
        let x = if end { px(100_000.) } else { px(-1.) };
        Pos { block: pos.block, offset: layout.index_for(point(x, at.y + layout.line_height * 0.5)) }
    }

    /// The text position under a point in the window.
    fn hit(&self, position: Point<Pixels>) -> Option<Pos> {
        let mut best: Option<(Pixels, usize)> = None;
        for (ix, id) in self.ids.iter().enumerate() {
            let Some((bounds, _)) = self.layouts.get(id) else { continue };
            let distance = if position.y < bounds.top() {
                bounds.top() - position.y
            } else if position.y > bounds.bottom() {
                position.y - bounds.bottom()
            } else {
                px(0.)
            };
            if best.is_none_or(|(d, _)| distance < d) {
                best = Some((distance, ix));
            }
        }
        let (_, ix) = best?;
        let (bounds, layout) = self.layout_of(ix)?;
        let local = point(position.x - bounds.origin.x, (position.y - bounds.origin.y).clamp(px(0.), layout.height() - px(1.)));
        Some(Pos { block: ix, offset: layout.index_for(local) })
    }

    // ---- Editing ----

    /// Removes the selection; the caret ends where it began.
    fn delete_selection(&mut self) {
        let (start, end) = self.ordered();
        if start == end {
            return;
        }
        if start.block == end.block {
            self.blocks[start.block].text.replace(start.offset..end.offset, Rich::default());
            self.touch(start.block);
        } else {
            let tail = self.blocks[end.block].text.slice(end.offset..self.blocks[end.block].text.len());
            for ix in (start.block + 1..=end.block).rev() {
                self.remove_block(ix);
            }
            let first = &mut self.blocks[start.block];
            if first.kind.has_text() {
                first.text.split_off(start.offset);
                first.text.append(tail);
            } else {
                *first = Block::new(Kind::Paragraph, tail);
            }
            self.touch(start.block);
        }
        self.set_caret(start, false);
    }

    fn style_for_typing(&self) -> Style {
        if let Some(style) = &self.pending {
            return style.clone();
        }
        let block = &self.blocks[self.head.block];
        if block.kind.is_verbatim() {
            return Style::default();
        }
        let offset = self.head.offset;
        let mut style = if offset > 0 {
            block.text.styles[prev_boundary(&block.text.text, offset)].clone()
        } else {
            block.text.styles.first().cloned().unwrap_or_default()
        };
        // Typing just after a formula does not add to it: it is drawn.
        if style.has(MATH) && block.text.styles.get(offset).is_none_or(|next| !next.has(MATH)) {
            style = style.with(MATH, false);
        }
        // Typing at the end of a link does not lengthen it.
        if style.link.is_some() && block.text.link_at(offset).is_none_or(|(range, _)| range.end == offset) {
            style.link = None;
        }
        style
    }

    /// Makes sure the caret is in a block that takes text.
    fn ensure_text_block(&mut self) {
        if !self.text_block(self.head.block) {
            let at = self.head.block + 1;
            self.insert_block(at, Block::paragraph());
            self.set_caret(Pos { block: at, offset: 0 }, false);
        }
    }

    fn insert_rich(&mut self, rich: Rich) {
        self.delete_selection();
        self.ensure_text_block();
        let pos = self.head;
        let len = rich.len();
        let block = &mut self.blocks[pos.block];
        let rich = if block.kind.is_verbatim() { Rich::plain(&rich.text) } else { rich };
        block.text.replace(pos.offset..pos.offset, rich);
        self.touch(pos.block);
        let caret = Pos { block: pos.block, offset: pos.offset + len };
        let pending = self.pending.take();
        self.set_caret(caret, false);
        self.pending = pending;
    }

    fn insert_typed(&mut self, text: &str, cx: &mut Context<Self>) {
        let style = self.style_for_typing();
        let mut rich = Rich::default();
        rich.push(text, &style);
        self.insert_rich(rich);
        if text.chars().count() == 1 {
            self.after_typing(text, cx);
        }
        self.goal_x = None;
        self.commit(cx);
    }

    /// Markdown typed by hand becomes formatting as soon as it is complete.
    fn after_typing(&mut self, typed: &str, cx: &mut Context<Self>) {
        let pos = self.head;
        let block = &self.blocks[pos.block];
        if block.kind.is_verbatim() {
            return;
        }
        let people = (typed == "@").then(|| crate::people::all(cx).to_vec()).filter(|people| !people.is_empty());
        if (typed == "/" && !self.composes) || people.is_some() {
            let before = block.text.text[..pos.offset - 1].chars().next_back();
            if before.is_none_or(|c| c.is_whitespace() || (people.is_some() && c == '(')) {
                self.menu = Some(Menu { block_id: self.ids[pos.block], slash: pos.offset - 1, selected: 0, people });
                self.menu_scroll.set_offset(Point::default());
                cx.notify();
            }
            return;
        }
        if typed == " "
            && (block.kind == Kind::Paragraph || block.kind.is_list())
            && let Some(kind) = model::block_shortcut(&block.text.text[..pos.offset])
            && (block.kind == Kind::Paragraph || kind.is_list())
        {
            let block = &mut self.blocks[pos.block];
            block.text.replace(0..pos.offset, Rich::default());
            if kind.is_verbatim() {
                block.text = Rich::plain(&block.text.text);
            }
            block.kind = kind;
            self.touch(pos.block);
            self.set_caret(Pos { block: pos.block, offset: 0 }, false);
            return;
        }
        if typed == "]"
            && block.kind == Kind::Paragraph
            && let Some((url, alt)) = model::embed_of(&block.text.text)
        {
            self.blocks[pos.block].text = Rich::default();
            self.set_caret(Pos { block: pos.block, offset: 0 }, false);
            self.insert_whole(Kind::Embed { url, alt }, cx);
            return;
        }
        if matches!(typed, "*" | "_" | "~" | "`" | "$" | "]" | ")")
            && let Some(shortcut) = model::inline_shortcut(&block.text, pos.offset)
        {
            let block = &mut self.blocks[pos.block];
            let mut content = block.text.slice(shortcut.content.clone());
            let all = 0..content.len();
            if shortcut.mark != 0 {
                content.set_mark(all.clone(), shortcut.mark, true);
            }
            if let Some(link) = &shortcut.link {
                content.set_link(all, Some(link));
            }
            let len = content.len();
            let start = shortcut.whole.start;
            block.text.replace(shortcut.whole, content);
            self.touch(pos.block);
            self.set_caret(Pos { block: pos.block, offset: start + len }, false);
            // What is typed next is plain again.
            let mut after = self.blocks[pos.block].text.styles.get(start + len - 1).cloned().unwrap_or_default();
            after.marks &= !shortcut.mark;
            after.link = None;
            self.pending = Some(after);
        }
    }

    /// A paste: a picture or files go up to the page's files (the page
    /// puts them in), text goes in here.
    fn paste_item(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) {
        match media::pasted(item) {
            media::Pasted::Image(image) => cx.emit(RichEvent::PasteImage(image)),
            media::Pasted::Files(paths) => cx.emit(RichEvent::DropFiles(paths)),
            media::Pasted::Text(text) => self.paste_text(&text, cx),
            media::Pasted::Nothing => {}
        }
    }

    fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.read_only || text.is_empty() {
            return;
        }
        let text = text.replace("\r\n", "\n");
        let verbatim = self.blocks[self.head.block].kind.is_verbatim();
        if verbatim {
            self.insert_rich(Rich::plain(&text));
        } else if !text.contains('\n') {
            self.insert_rich(model::parse_inline(&text));
        } else {
            let mut blocks = model::parse(&text);
            for block in &mut blocks {
                block.source = None;
            }
            self.insert_blocks(blocks);
        }
        self.goal_x = None;
        self.commit(cx);
    }

    /// Puts whole blocks in at the caret, splitting its block around them.
    fn insert_blocks(&mut self, mut new: Vec<Block>) {
        if new.is_empty() {
            return;
        }
        self.delete_selection();
        self.ensure_text_block();
        let pos = self.head;
        let tail = self.blocks[pos.block].text.split_off(pos.offset);
        let tail_kind = self.blocks[pos.block].kind.clone();
        self.touch(pos.block);
        let first = new.remove(0);
        let mut last = pos.block;
        let current = &mut self.blocks[pos.block];
        if current.text.is_empty() && current.kind == Kind::Paragraph {
            *current = first;
        } else if first.kind == Kind::Paragraph && !current.kind.is_verbatim() {
            current.text.append(first.text);
        } else {
            last += 1;
            self.insert_block(last, first);
        }
        for block in new {
            last += 1;
            self.insert_block(last, block);
        }
        let end = self.blocks[last].text.len();
        if !tail.is_empty() {
            let block = &mut self.blocks[last];
            if block.kind.has_text() && !block.kind.is_verbatim() {
                block.text.append(tail);
            } else {
                let kind = if tail_kind.is_verbatim() { Kind::Paragraph } else { tail_kind };
                self.insert_block(last + 1, Block::new(kind, tail));
            }
        }
        self.set_caret(Pos { block: last, offset: end }, false);
    }

    fn selected_markdown(&self) -> String {
        let (start, end) = self.ordered();
        if start.block == end.block {
            let block = &self.blocks[start.block];
            let slice = block.text.slice(start.offset..end.offset);
            return if block.kind.is_verbatim() { slice.text } else { model::inline_markdown(&slice) };
        }
        let mut blocks = Vec::new();
        for ix in start.block..=end.block {
            let mut block = self.blocks[ix].clone();
            if let Some(range) = self.selected_in(ix) {
                block.text = block.text.slice(range);
            }
            block.source = None;
            blocks.push(block);
        }
        model::serialize(&blocks)
    }

    /// Enter: a new block, the next list item, or the end of a list.
    fn newline(&mut self, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            self.apply_menu(None, cx);
            return;
        }
        self.delete_selection();
        let pos = self.head;
        let block = self.blocks[pos.block].clone();
        match &block.kind {
            kind if kind.is_atomic() => {
                self.insert_block(pos.block + 1, Block::paragraph());
                self.set_caret(Pos { block: pos.block + 1, offset: 0 }, false);
            }
            Kind::Math if pos.offset == block.text.len() => {
                // Enter at the end of a formula is done with it.
                self.insert_block(pos.block + 1, Block::paragraph());
                self.set_caret(Pos { block: pos.block + 1, offset: 0 }, false);
            }
            Kind::Code(_) | Kind::Raw | Kind::Math => {
                // Enter on an empty last line leaves the block.
                let text = &block.text.text;
                if pos.offset == text.len() && (text.ends_with('\n') || text.is_empty()) && !text.is_empty() {
                    let block = &mut self.blocks[pos.block];
                    block.text.split_off(text.len() - 1);
                    self.touch(pos.block);
                    self.insert_block(pos.block + 1, Block::paragraph());
                    self.set_caret(Pos { block: pos.block + 1, offset: 0 }, false);
                } else {
                    self.insert_rich(Rich::plain("\n"));
                }
            }
            kind if kind.is_list() && block.text.is_empty() => {
                // An empty item ends the list, a level at a time.
                let block = &mut self.blocks[pos.block];
                if block.indent > 0 {
                    block.indent -= 1;
                } else {
                    block.kind = Kind::Paragraph;
                }
                self.touch(pos.block);
            }
            Kind::Paragraph if matches!(block.text.text.as_str(), "---" | "***" | "___") => {
                self.blocks[pos.block] = Block::new(Kind::Divider, Rich::default());
                self.insert_block(pos.block + 1, Block::paragraph());
                self.set_caret(Pos { block: pos.block + 1, offset: 0 }, false);
            }
            Kind::Paragraph if block.text.text == "$$" && pos.offset == block.text.len() => {
                self.blocks[pos.block] = Block::new(Kind::Math, Rich::default());
                self.touch(pos.block);
                self.set_caret(Pos { block: pos.block, offset: 0 }, false);
            }
            Kind::Paragraph if block.text.text.starts_with("```") && pos.offset == block.text.len() => {
                let language = block.text.text.trim_start_matches('`').trim().to_owned();
                self.blocks[pos.block] = Block::new(Kind::Code(language), Rich::default());
                self.set_caret(Pos { block: pos.block, offset: 0 }, false);
            }
            kind => {
                let next_kind = match kind {
                    Kind::Todo(_) => Kind::Todo(false),
                    Kind::Numbered(n) => Kind::Numbered(n + 1),
                    Kind::Bullet => Kind::Bullet,
                    _ => Kind::Paragraph,
                };
                if pos.offset == 0 && !block.text.is_empty() {
                    // At the start: an empty block above, the caret stays.
                    let mut above = Block::new(next_kind, Rich::default());
                    above.indent = block.indent;
                    self.insert_block(pos.block, above);
                    self.set_caret(Pos { block: pos.block + 1, offset: 0 }, false);
                } else {
                    let tail = self.blocks[pos.block].text.split_off(pos.offset);
                    self.touch(pos.block);
                    let mut below = Block::new(next_kind, tail);
                    below.indent = block.indent;
                    self.insert_block(pos.block + 1, below);
                    self.set_caret(Pos { block: pos.block + 1, offset: 0 }, false);
                }
            }
        }
        self.goal_x = None;
        self.commit(cx);
    }

    fn delete_back(&mut self, word: bool, cx: &mut Context<Self>) {
        if self.has_selection() {
            self.delete_selection();
            self.commit(cx);
            return;
        }
        let pos = self.head;
        if pos.offset > 0 {
            let text = &self.blocks[pos.block].text.text;
            let mut from = if word { word_start(text, pos.offset) } else { prev_boundary(text, pos.offset) };
            // Someone's name goes as a whole.
            if let Some((range, link)) = self.blocks[pos.block].text.link_at(pos.offset - 1)
                && names_someone(&link)
                && range.end == pos.offset
            {
                from = range.start;
            }
            self.blocks[pos.block].text.replace(from..pos.offset, Rich::default());
            self.touch(pos.block);
            let pending = self.pending.take();
            self.set_caret(Pos { block: pos.block, offset: from }, false);
            self.pending = pending;
            self.commit(cx);
            return;
        }
        let block = self.blocks[pos.block].clone();
        // At the start of a block: first it loses its kind, then it joins the one above.
        if block.kind.is_list() && block.indent > 0 {
            self.blocks[pos.block].indent -= 1;
        } else if block.kind.is_atomic() {
            self.remove_block(pos.block);
            let back = pos.block.saturating_sub(1);
            let end = self.blocks[back].text.len();
            self.set_caret(Pos { block: back, offset: if pos.block == 0 { 0 } else { end } }, false);
        } else if block.kind != Kind::Paragraph && !(block.kind.is_verbatim() && !block.text.is_empty()) {
            let block = &mut self.blocks[pos.block];
            block.kind = Kind::Paragraph;
            if block.text.is_empty() {
                block.indent = 0;
            }
        } else if pos.block > 0 {
            let above = self.blocks[pos.block - 1].clone();
            if above.kind.is_atomic() {
                self.remove_block(pos.block - 1);
                self.set_caret(Pos { block: pos.block - 1, offset: 0 }, false);
            } else if above.kind.is_verbatim() && !block.text.is_empty() {
                self.set_caret(Pos { block: pos.block - 1, offset: above.text.len() }, false);
            } else {
                let removed = self.remove_block(pos.block);
                let above = &mut self.blocks[pos.block - 1];
                let at = above.text.len();
                let joined = if above.kind.is_verbatim() { Rich::plain(&removed.text.text) } else { removed.text };
                above.text.append(joined);
                self.touch(pos.block - 1);
                self.set_caret(Pos { block: pos.block - 1, offset: at }, false);
            }
        } else {
            return;
        }
        self.touch(self.head.block);
        self.commit(cx);
    }

    fn delete_forward(&mut self, word: bool, cx: &mut Context<Self>) {
        if self.has_selection() {
            self.delete_selection();
            self.commit(cx);
            return;
        }
        let pos = self.head;
        let len = self.blocks[pos.block].text.len();
        if pos.offset < len {
            let text = &self.blocks[pos.block].text.text;
            let to = if word { word_end(text, pos.offset) } else { next_boundary(text, pos.offset) };
            self.blocks[pos.block].text.replace(pos.offset..to, Rich::default());
            self.touch(pos.block);
        } else if pos.block + 1 < self.blocks.len() {
            let below = self.blocks[pos.block + 1].clone();
            if below.kind.is_atomic() || below.text.is_empty() {
                self.remove_block(pos.block + 1);
            } else if self.blocks[pos.block].kind.has_text() && !below.kind.is_verbatim() {
                let removed = self.remove_block(pos.block + 1);
                let current = &mut self.blocks[pos.block];
                let joined = if current.kind.is_verbatim() { Rich::plain(&removed.text.text) } else { removed.text };
                current.text.append(joined);
                self.touch(pos.block);
            }
        } else {
            return;
        }
        self.commit(cx);
    }

    fn indent(&mut self, outdent: bool, cx: &mut Context<Self>) {
        let (start, end) = self.ordered();
        if !self.has_selection() && self.blocks[start.block].kind.is_verbatim() && !outdent {
            self.insert_rich(Rich::plain("  "));
            self.commit(cx);
            return;
        }
        for ix in start.block..=end.block {
            if !self.blocks[ix].kind.is_list() {
                continue;
            }
            let limit = if ix == 0 || !self.blocks[ix - 1].kind.is_list() { 0 } else { self.blocks[ix - 1].indent + 1 };
            let block = &mut self.blocks[ix];
            block.indent = if outdent { block.indent.saturating_sub(1) } else { (block.indent + 1).min(limit).min(8) };
            self.touch(ix);
        }
        self.commit(cx);
    }

    fn toggle_mark(&mut self, mark: u8, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if !self.has_selection() {
            let style = self.style_for_typing();
            let on = !style.has(mark);
            self.pending = Some(style.with(mark, on));
            cx.notify();
            return;
        }
        let (start, end) = self.ordered();
        let ranges: Vec<(usize, Range<usize>)> = (start.block..=end.block)
            .filter(|ix| !self.blocks[*ix].kind.is_verbatim() && self.blocks[*ix].kind.has_text())
            .filter_map(|ix| self.selected_in(ix).filter(|r| !r.is_empty()).map(|r| (ix, r)))
            .collect();
        let on = !ranges.iter().all(|(ix, range)| self.blocks[*ix].text.all_have(range.clone(), mark));
        for (ix, range) in ranges {
            self.blocks[ix].text.set_mark(range, mark, on);
            self.touch(ix);
        }
        self.commit(cx);
    }

    /// Colours the selected text, or what is typed next: each of `color`
    /// and `highlight` given replaces the one there, 0 taking it away.
    fn set_tint(&mut self, color: Option<u8>, highlight: Option<u8>, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if !self.has_selection() {
            let mut style = self.style_for_typing();
            style.color = color.unwrap_or(style.color);
            style.highlight = highlight.unwrap_or(style.highlight);
            self.pending = Some(style);
            cx.notify();
            return;
        }
        let (start, end) = self.ordered();
        for ix in start.block..=end.block {
            if self.blocks[ix].kind.is_verbatim() || !self.blocks[ix].kind.has_text() {
                continue;
            }
            let Some(range) = self.selected_in(ix).filter(|r| !r.is_empty()) else { continue };
            self.blocks[ix].text.set_tint(range, color, highlight);
            self.touch(ix);
        }
        self.commit(cx);
    }

    /// The colour and highlight the whole selection has, where it has one.
    fn selected_tint(&self) -> (Option<u8>, Option<u8>) {
        let (start, end) = self.ordered();
        let mut colors = Vec::new();
        for ix in start.block..=end.block {
            let Some(range) = self.selected_in(ix).filter(|r| !r.is_empty()) else { continue };
            colors.extend(self.blocks[ix].text.styles[range].iter().map(|s| (s.color, s.highlight)));
        }
        let same = |pick: fn(&(u8, u8)) -> u8| {
            let first = pick(colors.first()?);
            colors.iter().all(|c| pick(c) == first).then_some(first)
        };
        (same(|c| c.0), same(|c| c.1))
    }

    fn render_tints(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let (color, highlight) = self.selected_tint();
        let swatch = |id: (&'static str, usize), chosen: bool| {
            div()
                .id(id)
                .size(px(26.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .border_1()
                .border_color(if chosen { theme.primary } else { theme.border })
                .cursor_pointer()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
        };
        let mut text_row = h_flex().gap_1();
        let mut back_row = h_flex().gap_1();
        for ix in 0..=TINTS.len() as u8 {
            let label = if ix == 0 { "Default".to_owned() } else { TINTS[ix as usize - 1].to_owned() };
            text_row = text_row.child(
                swatch(("tint-text", ix as usize), color == Some(ix))
                    .text_color(crate::theme::tint_text(ix, cx))
                    .child("A")
                    .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(format!("Text: {label}")).build(window, cx))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_tint(Some(ix), None, cx);
                        }),
                    ),
            );
            let label = if ix == 0 { "None".to_owned() } else { TINTS[ix as usize - 1].to_owned() };
            back_row = back_row.child(
                swatch(("tint-back", ix as usize), highlight == Some(ix))
                    .bg(if ix == 0 { theme.popover } else { crate::theme::tint_back(ix, cx) })
                    .when(ix == 0, |this| this.text_color(theme.muted_foreground).child(Icon::new(Lucide::Ban).xsmall()))
                    .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(format!("Highlight: {label}")).build(window, cx))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_tint(None, Some(ix), cx);
                        }),
                    ),
            );
        }
        let caption = |text: &'static str| div().text_xs().text_color(theme.muted_foreground).child(text);
        v_flex()
            .gap_1()
            .p_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .occlude()
            .child(caption("Text"))
            .child(text_row)
            .child(caption("Highlight"))
            .child(back_row)
    }

    fn set_kind(&mut self, kind: Kind, cx: &mut Context<Self>) {
        let (start, end) = self.ordered();
        if kind == Kind::Divider {
            let after = if self.blocks[start.block].text.is_empty() && start.block == end.block {
                self.blocks[start.block] = Block::new(Kind::Divider, Rich::default());
                start.block + 1
            } else {
                self.insert_block(end.block + 1, Block::new(Kind::Divider, Rich::default()));
                end.block + 2
            };
            if !self.text_block(after) {
                self.insert_block(after, Block::paragraph());
            }
            self.set_caret(Pos { block: after, offset: 0 }, false);
            self.commit(cx);
            return;
        }
        for ix in start.block..=end.block {
            let block = &mut self.blocks[ix];
            if !block.kind.has_text() {
                continue;
            }
            if kind.is_verbatim() || block.kind.is_verbatim() {
                block.text = Rich::plain(&block.text.text);
            }
            if !kind.is_list() {
                block.indent = 0;
            }
            block.kind = kind.clone();
            self.touch(ix);
        }
        self.commit(cx);
    }

    fn toggle_todo(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if let Some(block) = self.blocks.get_mut(ix)
            && let Kind::Todo(done) = block.kind
        {
            block.kind = Kind::Todo(!done);
            self.touch(ix);
            self.commit(cx);
        }
    }

    /// Asks for a link address for the selection, or for the link at the caret.
    fn edit_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let (start, end) = self.ordered();
        if start.block != end.block || self.blocks[start.block].kind.is_verbatim() {
            return;
        }
        let block = start.block;
        let text = &self.blocks[block].text;
        let (range, current) = if start != end {
            (start.offset..end.offset, text.styles[start.offset].link.clone())
        } else if let Some((range, link)) = text.link_at(start.offset) {
            (range, Some(link))
        } else {
            (start.offset..start.offset, None)
        };
        let current = current.map(|link| link.to_string()).unwrap_or_default();
        let this = cx.entity().downgrade();
        ui::prompt_text("Link address", &current, "Save", false, window, cx, move |url, window, cx| {
            let url = url.trim().to_owned();
            let _ = this.update(cx, |this, cx| {
                let range = range.start.min(this.blocks[block].text.len())..range.end.min(this.blocks[block].text.len());
                if range.is_empty() {
                    if url.is_empty() {
                        return;
                    }
                    let mut rich = Rich::default();
                    rich.push(&url, &Style { link: Some(url.as_str().into()), ..Style::default() });
                    this.set_caret(Pos { block, offset: range.start }, false);
                    this.insert_rich(rich);
                } else {
                    this.blocks[block].text.set_link(range, (!url.is_empty()).then_some(url.as_str()));
                    this.touch(block);
                }
                this.commit(cx);
                window.focus(&this.focus, cx);
            });
        });
    }

    /// Puts an uploaded picture or video in at the caret, as a block of its own.
    pub fn insert_media(&mut self, url: &str, alt: &str, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.insert_whole(Kind::Media { url: url.to_owned(), alt: alt.to_owned() }, cx);
    }

    /// Shows another page at the caret, given by its link.
    pub fn insert_embed(&mut self, title: &str, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        // A `wiki:` link names the page already.
        let alt = if url.starts_with("wiki:") { "" } else { title };
        self.insert_whole(Kind::Embed { url: url.to_owned(), alt: alt.to_owned() }, cx);
        window.focus(&self.focus, cx);
    }

    fn insert_whole(&mut self, kind: Kind, cx: &mut Context<Self>) {
        self.insert_blocks(vec![Block::new(kind, Rich::default())]);
        // Writing goes on below it.
        let at = self.head.block + 1;
        if !self.text_block(at) {
            self.insert_block(at, Block::paragraph());
        }
        self.set_caret(Pos { block: at, offset: 0 }, false);
        self.commit(cx);
    }

    /// Puts a link to an uploaded file in at the caret.
    pub fn insert_file_link(&mut self, name: &str, url: &str, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let mut rich = Rich::default();
        rich.push(name, &Style { link: Some(url.into()), ..Style::default() });
        self.insert_rich(rich);
        self.pending = Some(Style::default());
        self.commit(cx);
    }

    /// The due date of the to-do with the caret.
    pub fn due(&self) -> Option<String> {
        due_of(self.blocks.get(self.head.block)?).map(|(_, date)| date)
    }

    /// Gives the to-do with the caret another due date, or none.
    pub fn set_due(&mut self, date: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let ix = self.head.block;
        let known = self.blocks.get(ix).and_then(due_of).map(|(range, _)| range);
        self.anchor = self.head;
        if let Some(mut range) = known {
            let with = date.map(|date| Rich::plain(&format!("{DUE}{date}"))).unwrap_or_default();
            let text = &mut self.blocks[ix].text;
            // The space before it goes with it.
            if with.is_empty() && text.text[..range.start].ends_with(' ') {
                range.start -= 1;
            }
            let end = range.start + with.len();
            text.replace(range, with);
            self.touch(ix);
            self.set_caret(Pos { block: ix, offset: end }, false);
        } else if let Some(date) = date {
            let before = &self.blocks[ix].text.text[..self.head.offset];
            let space = if before.is_empty() || before.ends_with(char::is_whitespace) { "" } else { " " };
            self.insert_rich(Rich::plain(&format!("{space}{DUE}{date} ")));
        }
        self.commit(cx);
        window.focus(&self.focus, cx);
    }

    /// The block whose due date is drawn at `position`, and the end of it.
    fn due_at(&self, position: Point<Pixels>) -> Option<Pos> {
        (0..self.blocks.len()).find_map(|ix| {
            let (range, _) = due_of(&self.blocks[ix])?;
            let (bounds, layout) = self.layout_of(ix)?;
            let hit = layout.selection_rects(range.clone(), bounds.origin).iter().any(|rect| rect.contains(&position));
            hit.then_some(Pos { block: ix, offset: range.end })
        })
    }

    /// Inserts a link to a page at the caret, named after it.
    pub fn insert_page_link(&mut self, title: &str, target: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut rich = Rich::default();
        rich.push(title, &Style { link: Some(target.into()), ..Style::default() });
        self.insert_rich(rich);
        self.pending = Some(Style::default());
        self.commit(cx);
        window.focus(&self.focus, cx);
    }

    // ---- The `/` menu ----

    fn menu_query(&self) -> Option<String> {
        let menu = self.menu.as_ref()?;
        let ix = self.ids.iter().position(|id| *id == menu.block_id)?;
        let text = &self.blocks[ix].text.text;
        let sign = if menu.people.is_some() { "@" } else { "/" };
        if self.head.block != ix || self.head.offset <= menu.slash || text.get(menu.slash..menu.slash + 1) != Some(sign) {
            return None;
        }
        Some(text[menu.slash + 1..self.head.offset].to_lowercase())
    }

    fn menu_matches(&self) -> Vec<MenuItem> {
        let query = self.menu_query().unwrap_or_default();
        if let Some(people) = self.menu.as_ref().and_then(|menu| menu.people.as_ref()) {
            return crate::people::matching(people, &query)
                .into_iter()
                .map(|person| MenuItem {
                    label: person.name.clone().into(),
                    hint: "",
                    icon: None,
                    action: MenuAction::Mention(person),
                })
                .collect();
        }
        let words: Vec<&str> = query.split_whitespace().collect();
        menu_items()
            .into_iter()
            .filter(|item| {
                let label = item.label.to_lowercase().replace('-', "");
                words.iter().all(|word| label.contains(&word.replace('-', "")))
            })
            .collect()
    }

    fn update_menu(&mut self) {
        if self.menu.is_none() {
            return;
        }
        let query = self.menu_query();
        let close = match &query {
            None => true,
            // Nothing matches and a space was typed: it was not a command.
            Some(query) => self.menu_matches().is_empty() && (query.ends_with(' ') || query.len() > 20),
        };
        if close {
            self.menu = None;
        } else if let Some(menu) = &mut self.menu {
            // What was typed changed what is listed: its first is the best guess.
            if menu.people.is_some() {
                menu.selected = 0;
            }
            menu.selected = menu.selected.min(menu_items().len() - 1);
        }
    }

    fn apply_menu(&mut self, choice: Option<usize>, cx: &mut Context<Self>) {
        let matches = self.menu_matches();
        let Some(menu) = self.menu.take() else { return };
        let Some(item) = matches.get(choice.unwrap_or(menu.selected)) else { return };
        let Some(ix) = self.ids.iter().position(|id| *id == menu.block_id) else { return };
        // The typed command goes away.
        let end = self.head.offset.max(menu.slash + 1).min(self.blocks[ix].text.len());
        self.blocks[ix].text.replace(menu.slash..end, Rich::default());
        self.touch(ix);
        self.set_caret(Pos { block: ix, offset: menu.slash }, false);
        match item.action.clone() {
            MenuAction::Mention(person) => {
                let mut rich = Rich::default();
                let link = format!("{USER_SCHEME}{}", person.id);
                rich.push(&format!("@{}", person.name), &Style { link: Some(link.into()), ..Style::default() });
                rich.push(" ", &Style::default());
                self.insert_rich(rich);
                self.pending = Some(Style::default());
                self.commit(cx);
            }
            MenuAction::Kind(kind) => self.set_kind(kind, cx),
            MenuAction::LinkPage => {
                self.commit(cx);
                cx.emit(RichEvent::PickPage { embed: false });
            }
            MenuAction::EmbedPage => {
                self.commit(cx);
                cx.emit(RichEvent::PickPage { embed: true });
            }
            MenuAction::DueDate => {
                if matches!(self.blocks[ix].kind, Kind::Paragraph | Kind::Bullet | Kind::Numbered(_)) {
                    self.set_kind(Kind::Todo(false), cx);
                }
                self.commit(cx);
                cx.emit(RichEvent::PickDate);
            }
            MenuAction::Upload(media) => {
                self.commit(cx);
                cx.emit(RichEvent::Upload { media });
            }
        }
    }

    // ---- Actions ----

    fn on_move(&mut self, select: bool, step: impl FnOnce(&mut Self, Pos) -> Pos, window: &mut Window, cx: &mut Context<Self>) {
        let goal = self.goal_x;
        let from = if !select && self.has_selection() { self.head } else { self.head };
        let to = step(self, from);
        self.move_to(to, select, window, cx);
        self.goal_x = goal;
    }

    fn collapse_or(&mut self, start: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.has_selection() {
            return false;
        }
        let (first, last) = self.ordered();
        self.move_to(if start { first } else { last }, false, window, cx);
        true
    }

    fn render_menu(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let ix = self.ids.iter().position(|id| *id == menu.block_id)?;
        let (at, lh) = self.caret_point(Pos { block: ix, offset: menu.slash })?;
        let matches = self.menu_matches();
        let theme = cx.theme().clone();
        // Below the line, or above it where there is more room there. On a
        // phone the keyboard covers the bottom of the window, so the room is
        // measured in the part that can be seen.
        let visible = window.fully_visible_bounds();
        let room_below = visible.bottom() - (at.y + lh) - px(12.);
        let room_above = at.y - visible.top() - px(12.);
        let below = room_below >= px(340.) || room_below >= room_above;
        let room = if below { room_below } else { room_above };
        let list_height = (room - px(10.)).min(px(320.)).max(px(120.));
        let mut list =
            v_flex().id("slash-menu-list").max_h(list_height).track_scroll(&self.menu_scroll).overflow_y_scroll().p_1();
        if matches.is_empty() {
            let nothing = if menu.people.is_some() { "Nobody by that name" } else { "No matching blocks" };
            list = list.child(div().p_2().text_sm().text_color(theme.muted_foreground).child(nothing));
        }
        for (i, item) in matches.iter().enumerate() {
            let selected = i == menu.selected.min(matches.len().saturating_sub(1));
            list = list.child(
                h_flex()
                    .id(("slash-item", i))
                    .gap_3()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |this| this.bg(theme.accent))
                    .hover(|style| style.bg(theme.accent))
                    .children(item.icon.clone().map(|icon| {
                        div()
                            .size(px(32.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .child(Icon::new(icon).small())
                    }))
                    .when_some(
                        match &item.action {
                            MenuAction::Mention(person) => Some(person),
                            _ => None,
                        },
                        |this, person| this.child(ui::avatar(person, px(24.), cx)),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().text_sm().truncate().text_color(theme.foreground).child(item.label.clone()))
                            .when(!item.hint.is_empty(), |this| {
                                this.child(div().text_xs().text_color(theme.muted_foreground).child(item.hint))
                            }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.apply_menu(Some(i), cx);
                        }),
                    ),
            );
        }
        let panel = v_flex()
            .w(px(260.))
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .occlude()
            .child(list);
        let placed = if below {
            anchored().position(point(at.x, at.y + lh + px(4.)))
        } else {
            anchored().anchor(Anchor::BottomLeft).position(point(at.x, at.y - px(4.)))
        };
        Some(deferred(placed.snap_to_window_with_margin(px(8.)).child(panel)).with_priority(2).into_any_element())
    }

    fn toolbar_button(
        &self,
        id: &'static str,
        icon: Lucide,
        on: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let theme = cx.theme().clone();
        div()
            .id(id)
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .cursor_pointer()
            .text_color(if on { theme.primary } else { theme.foreground })
            .when(on, |this| this.bg(theme.accent))
            .hover(|style| style.bg(theme.accent))
            .child(Icon::new(icon).small())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    action(this, window, cx);
                }),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.has_selection() || self.selecting || self.read_only {
            return None;
        }
        let (start, end) = self.ordered();
        let (at, _) = self.caret_point(start)?;
        let all_have = |mark: u8| {
            (start.block..=end.block)
                .filter_map(|ix| self.selected_in(ix).filter(|r| !r.is_empty()).map(|r| self.blocks[ix].text.all_have(r, mark)))
                .fold(None, |acc: Option<bool>, have| Some(acc.unwrap_or(true) && have))
                .unwrap_or(false)
        };
        let theme = cx.theme().clone();
        let kind = &self.blocks[start.block].kind;
        let kind_label = match kind {
            Kind::Heading(n) => format!("H{n}"),
            Kind::Bullet => "List".into(),
            Kind::Numbered(_) => "Numbered".into(),
            Kind::Todo(_) => "To-do".into(),
            Kind::Quote => "Quote".into(),
            Kind::Code(_) => "Code".into(),
            Kind::Math => "Formula".into(),
            _ => "Text".into(),
        };
        let separator = || div().w(px(1.)).h(px(18.)).mx_1().bg(theme.border);
        let kinds = div()
            .id("kind-button")
            .h(px(28.))
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded_md()
            .cursor_pointer()
            .text_sm()
            .hover(|style| style.bg(theme.accent))
            .child(kind_label)
            .child(Icon::new(Lucide::ChevronDown).xsmall())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.kinds_open = !this.kinds_open;
                    this.tints_open = false;
                    cx.notify();
                }),
            );
        let bar = h_flex()
            .p_1()
            .gap(px(2.))
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .occlude()
            .child(kinds)
            .child(separator())
            .child(self.toolbar_button("tb-bold", Lucide::Bold, all_have(BOLD), cx, |this, _, cx| this.toggle_mark(BOLD, cx)))
            .child(self.toolbar_button("tb-italic", Lucide::Italic, all_have(ITALIC), cx, |this, _, cx| {
                this.toggle_mark(ITALIC, cx)
            }))
            .child(self.toolbar_button("tb-underline", Lucide::Underline, all_have(UNDERLINE), cx, |this, _, cx| {
                this.toggle_mark(UNDERLINE, cx)
            }))
            .child(self.toolbar_button("tb-strike", Lucide::Strikethrough, all_have(STRIKE), cx, |this, _, cx| {
                this.toggle_mark(STRIKE, cx)
            }))
            .child(self.toolbar_button("tb-code", Lucide::Code, all_have(CODE), cx, |this, _, cx| this.toggle_mark(CODE, cx)))
            .child(self.toolbar_button("tb-link", Lucide::Link, false, cx, |this, window, cx| this.edit_link(window, cx)))
            .when(self.can_comment, |this| {
                this.child(self.toolbar_button("tb-comment", Lucide::MessageSquarePlus, false, cx, |_, _, cx| {
                    cx.emit(RichEvent::Comment)
                }))
            })
            .child(self.toolbar_button("tb-color", Lucide::Baseline, self.tints_open, cx, |this, _, cx| {
                this.tints_open = !this.tints_open;
                this.kinds_open = false;
                cx.notify();
            }));

        let mut stack = v_flex().gap_1().child(bar);
        if self.kinds_open {
            let mut list = v_flex()
                .w(px(200.))
                .p_1()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .shadow_lg()
                .occlude();
            for (i, item) in menu_items().into_iter().enumerate().filter(|(_, item)| {
                matches!(&item.action, MenuAction::Kind(kind) if *kind != Kind::Divider)
            }) {
                let MenuAction::Kind(kind) = item.action.clone() else { continue };
                list = list.child(
                    h_flex()
                        .id(("kind-item", i))
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .text_sm()
                        .hover(|style| style.bg(theme.accent))
                        .children(item.icon.clone().map(|icon| Icon::new(icon).small()))
                        .child(item.label)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.kinds_open = false;
                                this.set_kind(kind.clone(), cx);
                            }),
                        ),
                );
            }
            stack = stack.child(list);
        }
        if self.tints_open {
            stack = stack.child(self.render_tints(cx));
        }
        Some(
            deferred(anchored().position(point(at.x, at.y - px(44.))).snap_to_window_with_margin(px(8.)).child(stack))
                .with_priority(2)
                .into_any_element(),
        )
    }

    /// Over a link at the caret: where it goes, to open, change or remove it.
    fn render_link_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.has_selection() || self.selecting || self.read_only || self.menu.is_some() {
            return None;
        }
        let pos = self.head;
        let (range, link) = self.blocks.get(pos.block)?.text.link_at(pos.offset)?;
        if names_someone(&link) {
            return None;
        }
        if range.end == pos.offset && range.start != pos.offset {
            // Just after a link: the caret has left it.
            if self.blocks[pos.block].text.styles.get(pos.offset).is_none_or(|s| s.link.as_ref() != Some(&link)) {
                return None;
            }
        }
        let (at, lh) = self.caret_point(pos)?;
        let theme = cx.theme().clone();
        let shown = if let Some(title) = link.strip_prefix("wiki:") {
            format!("Page: {title}")
        } else if link.starts_with("page:") {
            "Page link".to_owned()
        } else {
            link.to_string()
        };
        let target = link.to_string();
        let bar = h_flex()
            .p_1()
            .gap_1()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .occlude()
            .child(
                h_flex()
                    .id("link-open")
                    .px_2()
                    .h(px(28.))
                    .gap_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .text_color(theme.link)
                    .max_w(px(260.))
                    .hover(|style| style.bg(theme.accent))
                    .child(Icon::new(Lucide::ExternalLink).xsmall())
                    .child(div().truncate().child(shown))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(RichEvent::OpenLink(target.clone()));
                        }),
                    ),
            )
            .child(self.toolbar_button("link-edit", Lucide::Pencil, false, cx, |this, window, cx| this.edit_link(window, cx)))
            .child(self.toolbar_button("link-remove", Lucide::Unlink, false, cx, move |this, _, cx| {
                let block = this.head.block;
                this.blocks[block].text.set_link(range.clone(), None);
                this.touch(block);
                this.commit(cx);
            }));
        Some(
            deferred(anchored().position(point(at.x, at.y + lh + px(6.))).snap_to_window_with_margin(px(8.)).child(bar))
                .with_priority(2)
                .into_any_element(),
        )
    }
}

/// Where an offset in `old` text lands in `new`, the text of the same block
/// after an edit elsewhere.
fn map_offset(offset: usize, old: &str, new: &str) -> usize {
    if old == new {
        return offset;
    }
    crate::page::remap_selection(offset..offset, old, new).start
}

impl EntityInputHandler for RichEditor {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text = &self.blocks.get(self.head.block)?.text.text;
        let start = from_utf16(text, range.start);
        let end = from_utf16(text, range.end);
        adjusted.replace(to_utf16(text, start)..to_utf16(text, end));
        Some(text[start..end].to_owned())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let text = &self.blocks.get(self.head.block)?.text.text;
        let range = match self.selected_in(self.head.block) {
            Some(range) if self.anchor.block == self.head.block => range,
            _ => self.head.offset..self.head.offset,
        };
        Some(UTF16Selection {
            range: to_utf16(text, range.start)..to_utf16(text, range.end),
            reversed: self.head < self.anchor,
        })
    }

    fn set_selected_text_range(&mut self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>) {
        let block = self.head.block;
        let Some(current) = self.blocks.get(block).map(|b| b.text.text.clone()) else { return };
        let start = from_utf16(&current, range.start).min(current.len());
        let end = from_utf16(&current, range.end).clamp(start, current.len());
        self.anchor = Pos { block, offset: start };
        self.head = Pos { block, offset: end };
        cx.notify();
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let text = &self.blocks.get(self.head.block)?.text.text;
        self.marked.as_ref().map(|range| to_utf16(text, range.start)..to_utf16(text, range.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        self.paste_item(&item, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let block = self.head.block;
        let current = self.blocks[block].text.text.clone();
        let range = range.map(|r| from_utf16(&current, r.start)..from_utf16(&current, r.end)).or(self.marked.clone());
        if let Some(range) = range {
            self.anchor = Pos { block, offset: range.start };
            self.head = Pos { block, offset: range.end };
        }
        let composed = self.marked.take().is_some();
        if text.contains('\n') && !self.blocks[block].kind.is_verbatim() {
            self.paste_text(text, cx);
        } else if composed {
            self.insert_rich(Rich::plain(text));
            self.commit(cx);
        } else {
            self.insert_typed(text, cx);
        }
        window.notify_text_input_changed(&self.focus);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        new_selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let block = self.head.block;
        let current = self.blocks[block].text.text.clone();
        let mut range =
            range.map(|r| from_utf16(&current, r.start)..from_utf16(&current, r.end)).or(self.marked.clone());
        // A keyboard taking up a word already written composes over it.
        if range.is_none() && self.anchor == self.head {
            let caret = self.head.offset;
            range = crate::ime::composition_range(&current, caret, text);
        }
        if let Some(range) = range {
            self.anchor = Pos { block, offset: range.start };
            self.head = Pos { block, offset: range.end };
        }
        let start = self.ordered().0.offset;
        let style = self.style_for_typing();
        let mut rich = Rich::default();
        rich.push(text, &style);
        self.insert_rich(rich);
        self.marked = (!text.is_empty()).then(|| start..start + text.len());
        if let Some(selected) = new_selected {
            let at = start + from_utf16(text, selected.end);
            self.head = Pos { block, offset: at };
            self.anchor = self.head;
        }
        self.commit(cx);
        window.notify_text_input_changed(&self.focus);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let text = &self.blocks.get(self.head.block)?.text.text;
        let start = from_utf16(text, range.start);
        let end = from_utf16(text, range.end);
        let (bounds, layout) = self.layout_of(self.head.block)?;
        let a = layout.position(start);
        let b = layout.position(end);
        Some(Bounds::from_corners(
            bounds.origin + a,
            point(bounds.origin.x + b.x.max(a.x + px(1.)), bounds.origin.y + b.y + layout.line_height),
        ))
    }

    fn character_index_for_point(&mut self, position: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        let pos = self.hit(position)?;
        if pos.block != self.head.block {
            return None;
        }
        Some(to_utf16(&self.blocks[pos.block].text.text, pos.offset))
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.blocks.get(self.head.block)?.text.text.encode_utf16().count())
    }
}

impl Render for RichEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        let editing = focused && !self.read_only;
        let numbers = numbers(&self.blocks);
        let entity = cx.entity();
        let theme = cx.theme().clone();
        let only_empty = self.blocks.len() == 1 && self.blocks[0].is_empty_paragraph();
        // Ids of blocks no longer shown do not keep their layouts.
        let ids: std::collections::HashSet<u64> = self.ids.iter().copied().collect();
        self.layouts.retain(|id, _| ids.contains(id));
        load_media(&self.blocks, cx);
        let open: OpenLink = {
            let editor = entity.downgrade();
            Rc::new(move |url, cx| {
                let _ = editor.update(cx, |_, cx| cx.emit(RichEvent::OpenLink(url.to_owned())));
            })
        };
        let around = Around { page: self.page.clone(), open: Some(open), ..Default::default() };

        let mut column = v_flex().w_full();
        for (ix, block) in self.blocks.iter().enumerate() {
            let id = self.ids[ix];
            let is_head = ix == self.head.block;
            let selection = self.selected_in(ix);
            let raw_editing = shown_whole(&block.kind) && is_head && editing;
            let peers: Vec<PeerMark> = self
                .peers
                .iter()
                .map(|peer| PeerMark {
                    name: peer.name.clone(),
                    color: peer.color,
                    named: peer.named,
                    caret: (peer.head.block == ix).then_some(peer.head.offset),
                    selection: self.part_between(peer.anchor, peer.head, ix),
                })
                .filter(|peer| peer.caret.is_some() || peer.selection.is_some())
                .collect();
            let peer_color = peers.first().map(|peer| peer.color);
            let mut marks: Vec<(Range<usize>, Hsla)> = self
                .marks
                .iter()
                .filter_map(|mark| Some((self.part_between(mark.start, mark.end, ix)?, crate::theme::commented(mark.strong))))
                .collect();
            if let Some(found) = &self.found {
                let ranges = match found {
                    Found::Words(query) => query.marks(&block.text.text),
                    Found::Block(found) if *found == id => vec![0..block.text.len()],
                    Found::Block(_) => Vec::new(),
                };
                marks.extend(ranges.into_iter().map(|range| (range, crate::theme::commented(true))));
            }
            let commented = marks.first().map(|(_, color)| *color);
            let text = if !block.kind.has_text() || (shown_whole(&block.kind) && !raw_editing) {
                None
            } else {
                let (size, line) = text_metrics(&block.kind);
                let runs = text_runs(block, raw_editing, cx);
                let caret_here = (is_head && editing).then_some(self.head.offset);
                let mut element = BlockText::new(block.text.text.clone().into(), runs, rems(size), rems(line))
                    .math(inline_math(block, caret_here, cx))
                    .names(shown_instead(block, cx));
                let wants_placeholder = (is_head && editing) || (only_empty && !self.read_only);
                if wants_placeholder && block.text.is_empty() {
                    let text = if only_empty && !is_head || (only_empty && !focused) {
                        self.empty_text.clone()
                    } else {
                        placeholder_for(&block.kind).into()
                    };
                    let run = TextRun {
                        len: text.len(),
                        font: font(theme.font_family.clone()),
                        color: theme.muted_foreground.opacity(0.7),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    element = element.placeholder(text, run);
                }
                let caret = (is_head && editing && !self.has_selection()).then_some(self.head.offset);
                element = element.edit(EditState {
                    editor: entity.clone(),
                    block_id: id,
                    caret,
                    selection: selection.clone().filter(|r| !r.is_empty()),
                    takes_input: is_head && editing,
                    caret_color: theme.caret,
                    selection_color: theme.selection,
                    peers,
                    marks,
                });
                Some(element.into_any_element())
            };
            let drawn_whole = text.is_none();
            let mut row = block_row(block, numbers[ix], text, ("raw", id as usize).into(), &around, cx).id(("block", id as usize));
            // A whole block in the selection is shaded as a whole.
            let whole = selection.as_ref().is_some_and(|r| !block.kind.has_text() || (r.start == 0 && r.end == block.text.len() && shown_whole(&block.kind)));
            if whole || (block.kind.is_atomic() && is_head && editing) {
                row = row.bg(theme.selection.opacity(0.5)).rounded_md();
            } else if let Some(color) = peer_color.filter(|_| drawn_whole) {
                // No text to put someone's caret in: the block is theirs.
                row = row.bg(color.opacity(0.15)).rounded_md();
            } else if let Some(color) = commented.filter(|_| drawn_whole) {
                row = row.bg(color).rounded_md();
            }
            if block.kind.is_atomic() || (shown_whole(&block.kind) && !raw_editing) {
                let len = block.text.len();
                row = row.cursor_pointer().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if this.read_only {
                            return;
                        }
                        window.focus(&this.focus, cx);
                        this.move_to(Pos { block: ix, offset: len }, false, window, cx);
                    }),
                );
            }
            if matches!(block.kind, Kind::Todo(_)) {
                row = row.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        // The checkbox sits in the marker column at the row's left.
                        let Some((bounds, _)) = this.layout_of(ix) else { return };
                        if event.position.x < bounds.left() && event.position.x >= bounds.left() - px(28.) {
                            cx.stop_propagation();
                            this.toggle_todo(ix, cx);
                        }
                    }),
                );
            }
            column = column.child(row);
        }

        let menu = if editing { self.render_menu(window, cx) } else { None };
        let toolbar = if focused { self.render_toolbar(cx) } else { None };
        let link_bar = if editing { self.render_link_bar(cx) } else { None };

        div()
            .id("rich-editor")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .w_full()
            .when(!self.read_only, |this| {
                this.cursor_text().on_drop(cx.listener(|_, paths: &ExternalPaths, _, cx| {
                    cx.emit(RichEvent::DropFiles(paths.paths().to_vec()));
                }))
            })
            .on_action(cx.listener(|this, _: &MoveLeft, window, cx| {
                if !this.collapse_or(true, window, cx) {
                    this.on_move(false, |this, pos| this.left_of(pos, false), window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &MoveRight, window, cx| {
                if !this.collapse_or(false, window, cx) {
                    this.on_move(false, |this, pos| this.right_of(pos, false), window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &SelectLeft, window, cx| {
                this.on_move(true, |this, pos| this.left_of(pos, false), window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectRight, window, cx| {
                this.on_move(true, |this, pos| this.right_of(pos, false), window, cx)
            }))
            .on_action(cx.listener(|this, _: &WordLeft, window, cx| {
                this.on_move(false, |this, pos| this.left_of(pos, true), window, cx)
            }))
            .on_action(cx.listener(|this, _: &WordRight, window, cx| {
                this.on_move(false, |this, pos| this.right_of(pos, true), window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWordLeft, window, cx| {
                this.on_move(true, |this, pos| this.left_of(pos, true), window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWordRight, window, cx| {
                this.on_move(true, |this, pos| this.right_of(pos, true), window, cx)
            }))
            .on_action(cx.listener(|this, _: &MoveUp, window, cx| {
                if let Some(menu) = &mut this.menu {
                    menu.selected = menu.selected.saturating_sub(1);
                    this.menu_scroll.scroll_to_item(menu.selected);
                    cx.notify();
                    return;
                }
                let head = this.head;
                match this.vertical(head, false) {
                    Some(pos) => this.on_move(false, |_, _| pos, window, cx),
                    None if head.offset == 0 || this.row_edge(head, false).offset == 0 && head.block == 0 => {
                        cx.emit(RichEvent::ExitUp)
                    }
                    None => this.on_move(false, |_, _| Pos { block: head.block, offset: 0 }, window, cx),
                }
            }))
            .on_action(cx.listener(|this, _: &MoveDown, window, cx| {
                if this.menu.is_some() {
                    let count = this.menu_matches().len();
                    if let Some(menu) = &mut this.menu {
                        menu.selected = (menu.selected + 1).min(count.saturating_sub(1));
                        this.menu_scroll.scroll_to_item(menu.selected);
                    }
                    cx.notify();
                    return;
                }
                let head = this.head;
                let to = this.vertical(head, true).unwrap_or(Pos { block: head.block, offset: this.blocks[head.block].text.len() });
                this.on_move(false, |_, _| to, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectUp, window, cx| {
                let head = this.head;
                let to = this.vertical(head, false).unwrap_or(Pos { block: head.block, offset: 0 });
                this.on_move(true, |_, _| to, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectDown, window, cx| {
                let head = this.head;
                let to = this.vertical(head, true).unwrap_or(Pos { block: head.block, offset: this.blocks[head.block].text.len() });
                this.on_move(true, |_, _| to, window, cx);
            }))
            .on_action(cx.listener(|this, _: &LineStart, window, cx| {
                this.on_move(false, |this, pos| this.row_edge(pos, false), window, cx)
            }))
            .on_action(cx.listener(|this, _: &LineEnd, window, cx| {
                this.on_move(false, |this, pos| this.row_edge(pos, true), window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectLineStart, window, cx| {
                this.on_move(true, |this, pos| this.row_edge(pos, false), window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectLineEnd, window, cx| {
                this.on_move(true, |this, pos| this.row_edge(pos, true), window, cx)
            }))
            .on_action(cx.listener(|this, _: &DocStart, window, cx| this.on_move(false, |_, _| Pos::default(), window, cx)))
            .on_action(cx.listener(|this, _: &SelectDocStart, window, cx| {
                this.on_move(true, |_, _| Pos::default(), window, cx)
            }))
            .on_action(cx.listener(|this, _: &DocEnd, window, cx| {
                let last = this.blocks.len() - 1;
                let end = Pos { block: last, offset: this.blocks[last].text.len() };
                this.on_move(false, |_, _| end, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectDocEnd, window, cx| {
                let last = this.blocks.len() - 1;
                let end = Pos { block: last, offset: this.blocks[last].text.len() };
                this.on_move(true, |_, _| end, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectAll, window, cx| {
                // First the block, then everything.
                let block = this.head.block;
                let whole_block = this.anchor == Pos { block, offset: 0 }
                    && this.head == Pos { block, offset: this.blocks[block].text.len() };
                if whole_block || this.blocks[block].text.is_empty() {
                    let last = this.blocks.len() - 1;
                    this.anchor = Pos::default();
                    this.move_to(Pos { block: last, offset: this.blocks[last].text.len() }, true, window, cx);
                } else {
                    this.anchor = Pos { block, offset: 0 };
                    this.move_to(Pos { block, offset: this.blocks[block].text.len() }, true, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Submit, _, cx| {
                if this.composes { cx.emit(RichEvent::Submit) } else { cx.propagate() }
            }))
            .on_action(cx.listener(|this, _: &AddComment, _, cx| {
                if this.can_comment && this.has_selection() {
                    cx.emit(RichEvent::Comment);
                }
            }))
            .on_action(cx.listener(|this, _: &CopyText, _, cx| {
                if this.has_selection() {
                    cx.write_to_clipboard(ClipboardItem::new_string(this.selected_markdown()));
                }
            }))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                let open = std::mem::take(&mut this.kinds_open) | std::mem::take(&mut this.tints_open);
                if this.menu.take().is_some() || open {
                    cx.notify();
                } else if this.has_selection() {
                    let head = this.head;
                    this.move_to(head, false, window, cx);
                } else {
                    window.blur(cx);
                    // On Android this is the Back button: with nothing to
                    // cancel it goes on to the workspace (back to the list).
                    if cfg!(target_os = "android") {
                        cx.propagate();
                    }
                }
            }))
            .when(!self.read_only, |this| {
                this.on_action(cx.listener(|this, _: &CutText, _, cx| {
                    if this.has_selection() {
                        cx.write_to_clipboard(ClipboardItem::new_string(this.selected_markdown()));
                        this.delete_selection();
                        this.commit(cx);
                    }
                }))
                .on_action(cx.listener(|this, _: &PasteText, _, cx| {
                    if let Some(item) = cx.read_from_clipboard() {
                        this.paste_item(&item, cx);
                    }
                }))
                .on_action(cx.listener(|this, _: &DeleteBack, _, cx| this.delete_back(false, cx)))
                .on_action(cx.listener(|this, _: &DeleteWordBack, _, cx| this.delete_back(true, cx)))
                .on_action(cx.listener(|this, _: &DeleteForward, _, cx| this.delete_forward(false, cx)))
                .on_action(cx.listener(|this, _: &DeleteWordForward, _, cx| this.delete_forward(true, cx)))
                .on_action(cx.listener(|this, _: &Newline, _, cx| this.newline(cx)))
                .on_action(cx.listener(|this, _: &SoftNewline, _, cx| {
                    this.insert_rich(Rich::plain("\n"));
                    this.commit(cx);
                }))
                .on_action(cx.listener(|this, _: &Indent, _, cx| this.indent(false, cx)))
                .on_action(cx.listener(|this, _: &Outdent, _, cx| this.indent(true, cx)))
                .on_action(cx.listener(|this, _: &ToggleBold, _, cx| this.toggle_mark(BOLD, cx)))
                .on_action(cx.listener(|this, _: &ToggleItalic, _, cx| this.toggle_mark(ITALIC, cx)))
                .on_action(cx.listener(|this, _: &ToggleUnderline, _, cx| this.toggle_mark(UNDERLINE, cx)))
                .on_action(cx.listener(|this, _: &ToggleStrike, _, cx| this.toggle_mark(STRIKE, cx)))
                .on_action(cx.listener(|this, _: &ToggleCode, _, cx| this.toggle_mark(CODE, cx)))
                .on_action(cx.listener(|this, _: &EditLink, window, cx| {
                    // Without something to link, the key is the workspace's.
                    if this.has_selection() || this.blocks[this.head.block].text.link_at(this.head.offset).is_some() {
                        this.edit_link(window, cx);
                    } else {
                        cx.propagate();
                    }
                }))
                .on_action(cx.listener(|_, _: &UndoEdit, _, cx| cx.emit(RichEvent::Undo)))
                .on_action(cx.listener(|_, _: &RedoEdit, _, cx| cx.emit(RichEvent::Redo)))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.found = None;
                    if !this.read_only
                        && event.click_count == 1
                        && !event.modifiers.modified()
                        && let Some(pos) = this.due_at(event.position)
                    {
                        this.move_to(pos, false, window, cx);
                        cx.emit(RichEvent::PickDate);
                        return;
                    }
                    if !this.read_only {
                        window.request_virtual_keyboard();
                    }
                    let Some(pos) = this.hit(event.position) else { return };
                    this.kinds_open = false;
                    this.tints_open = false;
                    this.drag_unit = None;
                    if event.modifiers.shift {
                        this.move_to(pos, true, window, cx);
                    } else if event.click_count >= 2 {
                        let blocks = event.click_count >= 3;
                        let (start, end) = this.unit_at(pos, blocks);
                        this.drag_unit = Some(DragUnit { start, end, blocks });
                        this.anchor = start;
                        this.move_to(end, true, window, cx);
                    } else {
                        this.move_to(pos, false, window, cx);
                        // A reader, or a writer holding Ctrl or Cmd, follows links.
                        if (this.read_only || event.modifiers.control || event.modifiers.platform)
                            && let Some((_, link)) = this.blocks[pos.block].text.link_at(pos.offset)
                        {
                            cx.emit(RichEvent::OpenLink(link.to_string()));
                            return;
                        }
                        // Of several over one another, the last one drawn.
                        if let Some(mark) = this.marks.iter().rev().find(|mark| mark.start <= pos && pos < mark.end) {
                            cx.emit(RichEvent::PickMark(mark.id.clone()));
                        }
                    }
                    this.selecting = true;
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if !this.selecting || event.pressed_button != Some(MouseButton::Left) {
                    return;
                }
                let Some(pos) = this.hit(event.position) else { return };
                // After a double or triple click, whole words or blocks from
                // the first one: dragging back keeps it all selected.
                let (anchor, head) = match this.drag_unit {
                    Some(unit) => {
                        let (start, end) = this.unit_at(pos, unit.blocks);
                        if start < unit.start { (unit.end, start) } else { (unit.start, end.max(unit.end)) }
                    }
                    None => (this.anchor, pos),
                };
                if anchor != this.anchor || head != this.head {
                    this.anchor = anchor;
                    this.move_to(head, true, window, cx);
                }
            }))
            .capture_any_mouse_up(cx.listener(|this, _: &MouseUpEvent, _, cx| {
                this.drag_unit = None;
                if this.selecting {
                    this.selecting = false;
                    cx.notify();
                }
            }))
            .child(column)
            .children(menu)
            .children(toolbar)
            .children(link_bar)
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: that brings in GPUI's own `test` attribute.
    use super::{headings_of, word_at};
    use super::model::{self, Kind};

    #[test]
    fn word_at_finds_words_spaces_and_marks() {
        let text = "one  two, été";
        assert_eq!(word_at(text, 0), 0..3);
        assert_eq!(word_at(text, 2), 0..3);
        assert_eq!(word_at(text, 3), 3..5);
        assert_eq!(word_at(text, 6), 5..8);
        assert_eq!(word_at(text, 8), 8..9);
        assert_eq!(word_at(text, text.len()), 10..text.len());
        assert_eq!(word_at("", 0), 0..0);
    }

    #[test]
    fn headings_list_levels_and_plain_text() {
        let blocks = model::parse(
            "# Intro\n\nSome text.\n\n## The **bold** part\n\n- an item\n\n### With [a link](https://example.com) and `code`\n\n#\n\n###### Last",
        );
        let headings = headings_of(&blocks);
        let found: Vec<(u8, &str)> = headings.iter().map(|h| (h.level, h.text.as_str())).collect();
        assert_eq!(
            found,
            [(1, "Intro"), (2, "The bold part"), (3, "With a link and code"), (6, "Last")]
        );
        // Indices point at the heading blocks themselves.
        for heading in &headings {
            assert_eq!(blocks[heading.block].kind, Kind::Heading(heading.level));
        }
    }
}
