//! The note as the editor sees it: a list of typed blocks whose text carries
//! inline styles, read from markdown and written back to markdown.
//!
//! Markdown stays the stored form, so that agents and other clients read and
//! write plain markdown. A block that was not changed keeps the exact source
//! it was read from; only edited blocks are written out again.
//!
//! Empty paragraphs, which markdown cannot hold, are stored as extra blank
//! lines: `k` blank lines between two blocks stand for `k - 1` empty ones.

use std::ops::Range;
use std::sync::Arc;

use clown_core::links::PAGE_SCHEME;

pub const BOLD: u8 = 1;
pub const ITALIC: u8 = 2;
pub const STRIKE: u8 = 4;
pub const CODE: u8 = 8;
pub const UNDERLINE: u8 = 16;
/// A formula: the text is its LaTeX, written `$…$`.
pub const MATH: u8 = 32;

/// Colours text and its highlight can have, by the names notes store them
/// under. A style refers to one by its place here, counting from 1.
pub const TINTS: [&str; 8] = ["red", "orange", "yellow", "green", "teal", "blue", "purple", "grey"];

/// The place of a colour in [`TINTS`], counting from 1; 0 for none.
pub fn tint_named(name: &str) -> u8 {
    let name = name.trim().to_ascii_lowercase();
    let name = if name == "gray" { "grey".to_owned() } else { name };
    TINTS.iter().position(|t| *t == name).map_or(0, |ix| ix as u8 + 1)
}

/// The style of one byte of text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub marks: u8,
    /// Where a link goes: a URL, `page:<id>`, `wiki:<title>` or, naming
    /// someone, `user:<id>`.
    pub link: Option<Arc<str>>,
    /// The text's colour, as a place in [`TINTS`]; 0 for the usual one.
    pub color: u8,
    /// The colour behind the text, as a place in [`TINTS`]; 0 for none.
    pub highlight: u8,
}

impl Style {
    pub fn has(&self, mark: u8) -> bool {
        self.marks & mark != 0
    }

    pub fn with(mut self, mark: u8, on: bool) -> Self {
        if on {
            self.marks |= mark
        } else {
            self.marks &= !mark
        }
        self
    }
}

/// Text with a style for each of its bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rich {
    pub text: String,
    pub styles: Vec<Style>,
}

impl Rich {
    pub fn plain(text: &str) -> Self {
        Self { text: text.to_owned(), styles: vec![Style::default(); text.len()] }
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn push(&mut self, text: &str, style: &Style) {
        self.text.push_str(text);
        self.styles.extend(std::iter::repeat_n(style.clone(), text.len()));
    }

    pub fn append(&mut self, other: Rich) {
        self.text.push_str(&other.text);
        self.styles.extend(other.styles);
    }

    pub fn slice(&self, range: Range<usize>) -> Rich {
        Rich { text: self.text[range.clone()].to_owned(), styles: self.styles[range].to_vec() }
    }

    pub fn replace(&mut self, range: Range<usize>, with: Rich) {
        self.text.replace_range(range.clone(), &with.text);
        self.styles.splice(range, with.styles);
    }

    /// Splits off everything from `at` on.
    pub fn split_off(&mut self, at: usize) -> Rich {
        Rich { text: self.text.split_off(at), styles: self.styles.split_off(at) }
    }

    /// Whether every byte of `range` has `mark`.
    pub fn all_have(&self, range: Range<usize>, mark: u8) -> bool {
        !range.is_empty() && self.styles[range].iter().all(|style| style.has(mark))
    }

    pub fn set_mark(&mut self, range: Range<usize>, mark: u8, on: bool) {
        for style in &mut self.styles[range] {
            *style = std::mem::take(style).with(mark, on);
        }
    }

    /// Colours `range`: each of `color` and `highlight` that is given
    /// replaces the one there (0 takes it away).
    pub fn set_tint(&mut self, range: Range<usize>, color: Option<u8>, highlight: Option<u8>) {
        for style in &mut self.styles[range] {
            if let Some(color) = color {
                style.color = color;
            }
            if let Some(highlight) = highlight {
                style.highlight = highlight;
            }
        }
    }

    pub fn set_link(&mut self, range: Range<usize>, link: Option<&str>) {
        let link: Option<Arc<str>> = link.map(Arc::from);
        for style in &mut self.styles[range] {
            style.link = link.clone();
        }
    }

    /// Runs of equal style, as byte ranges.
    pub fn runs(&self) -> Vec<(Range<usize>, &Style)> {
        let mut runs: Vec<(Range<usize>, &Style)> = Vec::new();
        for (i, style) in self.styles.iter().enumerate() {
            match runs.last_mut() {
                Some((range, last)) if *last == style => range.end = i + 1,
                _ => runs.push((i..i + 1, style)),
            }
        }
        runs
    }

    /// The range of the link around `offset`, if there is one.
    pub fn link_at(&self, offset: usize) -> Option<(Range<usize>, Arc<str>)> {
        let probe = if offset < self.len() && self.styles[offset].link.is_some() {
            offset
        } else if offset > 0 && self.styles[offset - 1].link.is_some() {
            offset - 1
        } else {
            return None;
        };
        let link = self.styles[probe].link.clone()?;
        let same = |i: &usize| self.styles[*i].link.as_ref() == Some(&link);
        let start = (0..probe).rev().take_while(same).last().unwrap_or(probe);
        let end = (probe..self.len()).take_while(same).last().map_or(probe, |i| i + 1);
        Some((start..end, link))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Paragraph,
    Heading(u8),
    Bullet,
    /// The number the item was written with.
    Numbered(u32),
    Todo(bool),
    Quote,
    /// Its language, possibly empty. The text is the code, unstyled.
    Code(String),
    Divider,
    /// A picture, video or other uploaded file shown on a line of its own:
    /// `![alt](url)`.
    Media { url: String, alt: String },
    /// Another page shown in place, or one section of it: `![[Page#Section]]`,
    /// here the link `wiki:Page#Section`, or `![Name](page:ID)`.
    Embed { url: String, alt: String },
    /// Markdown the editor does not model (tables, HTML, images…). The text
    /// is its source, edited as it is and shown formatted.
    Raw,
    /// A formula on a line of its own, `$$…$$`. The text is its LaTeX.
    Math,
}

impl Kind {
    pub fn is_list(&self) -> bool {
        matches!(self, Kind::Bullet | Kind::Numbered(_) | Kind::Todo(_))
    }

    /// Whether the text is plain source rather than styled text.
    pub fn is_verbatim(&self) -> bool {
        matches!(self, Kind::Code(_) | Kind::Raw | Kind::Math)
    }

    pub fn has_text(&self) -> bool {
        !self.is_atomic()
    }

    /// Whether the block is one piece, selected and deleted whole, with no
    /// text to place a caret in.
    pub fn is_atomic(&self) -> bool {
        matches!(self, Kind::Divider | Kind::Media { .. } | Kind::Embed { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub kind: Kind,
    /// Nesting depth of a list item.
    pub indent: u8,
    pub text: Rich,
    /// The markdown this block was read from, while it is unchanged.
    pub source: Option<String>,
}

impl Block {
    pub fn new(kind: Kind, text: Rich) -> Self {
        Self { kind, indent: 0, text, source: None }
    }

    pub fn paragraph() -> Self {
        Self::new(Kind::Paragraph, Rich::default())
    }

    pub fn is_empty_paragraph(&self) -> bool {
        self.kind == Kind::Paragraph && self.text.is_empty()
    }
}

// ---- Reading markdown ----

fn fence_of(line: &str) -> Option<(char, usize, String)> {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|c| *c == ch).count();
    if count < 3 {
        return None;
    }
    let info = trimmed[count..].trim().to_owned();
    if ch == '`' && info.contains('`') {
        return None;
    }
    Some((ch, count, info))
}

fn heading_of(line: &str) -> Option<(u8, &str)> {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &trimmed[level..];
    if rest.is_empty() {
        return Some((level as u8, ""));
    }
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    // A closing run of #s is not part of the heading.
    let mut text = rest.trim();
    let without = text.trim_end_matches('#');
    if without.len() < text.len() && (without.is_empty() || without.ends_with([' ', '\t'])) {
        text = without.trim_end();
    }
    Some((level as u8, text))
}

fn is_divider(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(ch) = trimmed.chars().next() else { return false };
    if !matches!(ch, '-' | '*' | '_') || line.len() - line.trim_start().len() > 3 {
        return false;
    }
    trimmed.chars().all(|c| c == ch || c == ' ' || c == '\t') && trimmed.chars().filter(|c| *c == ch).count() >= 3
}

/// A list item's start: its indent in columns, its kind, where its text
/// starts, and the width of its marker for nesting under it.
struct ItemStart {
    columns: usize,
    kind: Kind,
    content: usize,
    /// The marker and the space after it, which items nested under this
    /// one are indented by.
    width: usize,
}

fn item_of(line: &str) -> Option<ItemStart> {
    let columns: usize = line.chars().take_while(|c| *c == ' ' || *c == '\t').map(|c| if c == '\t' { 4 } else { 1 }).sum();
    let leading = line.len() - line.trim_start_matches([' ', '\t']).len();
    let rest = &line[leading..];
    let (kind, marker_len) = if rest.starts_with(['-', '*', '+']) {
        (Kind::Bullet, 1)
    } else {
        let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        if !(1..=9).contains(&digits) || !rest[digits..].starts_with(['.', ')']) {
            return None;
        }
        (Kind::Numbered(rest[..digits].parse().unwrap_or(1)), digits + 1)
    };
    let after = &rest[marker_len..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    let mut content = leading + marker_len + (after.len() - after.trim_start_matches([' ', '\t']).len()).min(4);
    if after.trim().is_empty() {
        content = line.len();
    }
    let width = (content - leading).max(marker_len + 1);
    let mut kind = kind;
    let text = &line[content.min(line.len())..];
    if kind == Kind::Bullet || matches!(kind, Kind::Numbered(_)) {
        for (pattern, done) in [("[ ] ", false), ("[x] ", true), ("[X] ", true)] {
            if text.starts_with(pattern) || text == pattern.trim_end() {
                kind = Kind::Todo(done);
                content = (content + pattern.len()).min(line.len());
                break;
            }
        }
    }
    Some(ItemStart { columns, kind, content, width })
}

fn is_table_start(line: &str, next: Option<&str>) -> bool {
    let is_delimiter = |row: &str| {
        let row = row.trim();
        row.contains('-') && row.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
    };
    line.trim_start().starts_with('|') && next.is_some_and(is_delimiter)
}

fn is_html_start(line: &str) -> bool {
    const TAGS: [&str; 16] = [
        "div", "table", "details", "summary", "pre", "section", "figure", "iframe", "video", "audio", "center", "p",
        "img", "br", "hr", "blockquote",
    ];
    let trimmed = line.trim_start();
    if trimmed.starts_with("<!--") {
        return true;
    }
    let Some(rest) = trimmed.strip_prefix('<') else { return false };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
    TAGS.contains(&name.as_str())
}

/// The alt text and address of a line that is exactly one image.
pub fn image_of(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let rest = line.strip_prefix("![")?;
    let (end, url, after) = link_after(line, 1)?;
    if after != line.len() || url.is_empty() {
        return None;
    }
    let alt = rest[..end - 2].replace("\\]", "]").replace("\\[", "[");
    Some((alt, url))
}

/// The page that a line shows when it is exactly one embed: its link and the
/// text after a `|`, if any.
pub fn embed_of(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if let Some(inner) = line.strip_prefix("![[").and_then(|rest| rest.strip_suffix("]]")) {
        let (target, alt) = inner.split_once('|').unwrap_or((inner, ""));
        let title = target.split('#').next().unwrap_or("").trim();
        let whole = !inner.contains('[') && !inner.contains("]]") && !title.is_empty();
        return whole.then(|| (format!("wiki:{}", target.trim()), alt.trim().to_owned()));
    }
    image_of(line).filter(|(_, url)| url.starts_with(PAGE_SCHEME)).map(|(alt, url)| (url, alt))
}

fn is_image_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("![") && trimmed.ends_with(')')
}

/// Whether a line begins a block of its own, so that it ends a paragraph.
fn starts_block(line: &str, next: Option<&str>) -> bool {
    fence_of(line).is_some()
        || line.trim_start().starts_with("$$")
        || heading_of(line).is_some()
        || is_divider(line)
        || item_of(line).is_some()
        || line.trim_start().starts_with('>')
        || is_table_start(line, next)
        || is_html_start(line)
        || image_of(line).is_some()
        || embed_of(line).is_some()
}

/// Reads a whole note.
pub fn parse(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect();
    let mut blocks: Vec<Block> = Vec::new();
    let mut blank = 0usize;
    let mut seen_content = false;
    // Content columns of the list items that later items may nest under.
    let mut nesting: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            blank += 1;
            i += 1;
            continue;
        }
        // Blank lines before this block: k of them stand for k - 1 empty
        // paragraphs, or k at the very top.
        let empties = if seen_content { blank.saturating_sub(1) } else { blank };
        blocks.extend(std::iter::repeat_n(Block::paragraph(), empties));
        blank = 0;
        seen_content = true;

        let start = i;
        let next = lines.get(i + 1).copied();
        let mut block = if let Some((ch, count, info)) = fence_of(line) {
            i += 1;
            let mut body = Vec::new();
            while i < lines.len() {
                if let Some((close, close_count, close_info)) = fence_of(lines[i])
                    && close == ch
                    && close_count >= count
                    && close_info.is_empty()
                {
                    i += 1;
                    break;
                }
                body.push(lines[i]);
                i += 1;
            }
            Block::new(Kind::Code(info), Rich::plain(&body.join("\n")))
        } else if let Some(first) = line.trim().strip_prefix("$$") {
            // A formula runs to the line that ends in `$$`, or to the end.
            let mut body = Vec::new();
            let mut rest = first;
            loop {
                i += 1;
                if let Some(last) = rest.trim_end().strip_suffix("$$") {
                    body.push(last.to_owned());
                    break;
                }
                body.push(rest.to_owned());
                match lines.get(i) {
                    Some(line) => rest = line,
                    None => break,
                }
            }
            let source = body.join("\n");
            Block::new(Kind::Math, Rich::plain(source.trim()))
        } else if let Some((level, title)) = heading_of(line) {
            i += 1;
            Block::new(Kind::Heading(level), parse_inline(title))
        } else if is_divider(line) {
            i += 1;
            Block::new(Kind::Divider, Rich::default())
        } else if let Some(item) = item_of(line) {
            i += 1;
            let mut text = vec![line[item.content.min(line.len())..].to_owned()];
            // Continuation lines: indented under the item, or lazy ones.
            while i < lines.len() && !lines[i].trim().is_empty() && !starts_block(lines[i], lines.get(i + 1).copied()) {
                text.push(lines[i].trim_start().to_owned());
                i += 1;
            }
            let mut block = Block::new(item.kind, parse_inline(&text.join("\n")));
            while nesting.last().is_some_and(|column| item.columns < *column) {
                nesting.pop();
            }
            block.indent = nesting.len().min(8) as u8;
            nesting.push(item.columns + item.width);
            block
        } else if line.trim_start().starts_with('>') {
            let mut text = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let rest = &lines[i].trim_start()[1..];
                text.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
                i += 1;
            }
            Block::new(Kind::Quote, parse_inline(&text.join("\n")))
        } else if let Some((url, alt)) = embed_of(line) {
            i += 1;
            Block::new(Kind::Embed { url, alt }, Rich::default())
        } else if let Some((alt, url)) = image_of(line) {
            i += 1;
            Block::new(Kind::Media { url, alt }, Rich::default())
        } else if is_table_start(line, next) || is_html_start(line) || is_image_line(line) || line.starts_with("    ") {
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            Block::new(Kind::Raw, Rich::plain(&lines[start..i].join("\n")))
        } else {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() && !starts_block(lines[i], lines.get(i + 1).copied()) {
                i += 1;
            }
            let text: Vec<&str> = lines[start..i].iter().map(|line| line.trim_start()).collect();
            Block::new(Kind::Paragraph, parse_inline(&text.join("\n")))
        };
        if !block.kind.is_list() {
            nesting.clear();
        }
        block.source = Some(lines[start..i].join("\n"));
        blocks.push(block);
    }
    // Trailing blank lines: one is only the end of the last line.
    let trailing = if seen_content { blank.saturating_sub(1) } else { blank };
    blocks.extend(std::iter::repeat_n(Block::paragraph(), trailing));
    blocks
}

fn is_punctuation(c: char) -> bool {
    c.is_ascii_punctuation()
}

/// Reads inline markdown: emphasis, code, strike-through, links.
pub fn parse_inline(source: &str) -> Rich {
    let mut out = Rich::default();
    inline_into(source, &Style::default(), &mut out);
    out
}

/// Where the `$` closing a formula opened by the `$` at `open` is. As in
/// pandoc: the opening `$` is followed by a non-space, the closing one
/// follows a non-space and is not followed by a digit, and a formula stays
/// on one line.
fn math_close(source: &str, open: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let first = *bytes.get(open + 1)?;
    if first.is_ascii_whitespace() || first == b'$' {
        return None;
    }
    let mut j = open + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b'\n' => return None,
            b'$' if j > open + 1
                && !bytes[j - 1].is_ascii_whitespace()
                && !bytes.get(j + 1).is_some_and(u8::is_ascii_digit) =>
            {
                return Some(j);
            }
            _ => j += 1,
        }
    }
    None
}

fn inline_into(source: &str, style: &Style, out: &mut Rich) {
    let bytes = source.as_bytes();
    let mut plain_start = 0;
    let mut i = 0;
    let flush = |out: &mut Rich, from: usize, to: usize| {
        if from < to {
            out.push(&source[from..to], style);
        }
    };
    while i < bytes.len() {
        let c = bytes[i];
        // An escaped punctuation character is itself.
        if c == b'\\' && i + 1 < bytes.len() && is_punctuation(bytes[i + 1] as char) {
            flush(out, plain_start, i);
            out.push(&source[i + 1..i + 2], style);
            i += 2;
            plain_start = i;
            continue;
        }
        if c == b'$'
            && let Some(close) = math_close(source, i)
        {
            flush(out, plain_start, i);
            out.push(&source[i + 1..close], &style.clone().with(MATH, true));
            i = close + 1;
            plain_start = i;
            continue;
        }
        if c == b'`' {
            let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
            if let Some(close) = find_backtick_run(source, i + run, run) {
                flush(out, plain_start, i);
                let mut code = &source[i + run..close];
                if code.len() >= 2 && code.starts_with(' ') && code.ends_with(' ') && !code.trim().is_empty() {
                    code = &code[1..code.len() - 1];
                }
                out.push(code, &style.clone().with(CODE, true));
                i = close + run;
                plain_start = i;
            } else {
                i += run;
            }
            continue;
        }
        if c == b'[' && bytes.get(i + 1) == Some(&b'[')
            && let Some(close) = source[i + 2..].find("]]").map(|at| at + i + 2)
            && !source[i + 2..close].contains('\n')
            && !source[i + 2..close].trim().is_empty()
        {
            flush(out, plain_start, i);
            let inner = &source[i + 2..close];
            let (target, shown) = match inner.split_once('|') {
                Some((target, alias)) => (target.trim(), alias.trim()),
                None => (inner.trim(), inner.trim()),
            };
            let mut link = style.clone();
            link.link = Some(Arc::from(format!("wiki:{target}").as_str()));
            out.push(shown, &link);
            i = close + 2;
            plain_start = i;
            continue;
        }
        if c == b'[' && !(i > 0 && bytes[i - 1] == b'!')
            && let Some((text_end, url, end)) = link_after(source, i)
        {
            flush(out, plain_start, i);
            let mut link = style.clone();
            link.link = Some(Arc::from(url.as_str()));
            inline_into(&source[i + 1..text_end], &link, out);
            i = end;
            plain_start = i;
            continue;
        }
        if source[i..].starts_with("<span")
            && let Some((inner, tint, end)) = span_after(source, i)
        {
            flush(out, plain_start, i);
            let mut tinted = style.clone();
            if let Some(color) = tint.0 {
                tinted.color = color;
            }
            if let Some(highlight) = tint.1 {
                tinted.highlight = highlight;
            }
            inline_into(&source[inner], &tinted, out);
            i = end;
            plain_start = i;
            continue;
        }
        if source[i..].starts_with("<u>")
            && let Some(close) = source[i + 3..].find("</u>").map(|at| at + i + 3)
        {
            flush(out, plain_start, i);
            inline_into(&source[i + 3..close], &style.clone().with(UNDERLINE, true), out);
            i = close + 4;
            plain_start = i;
            continue;
        }
        if c == b'*' || c == b'_' || c == b'~' {
            let run = bytes[i..].iter().take_while(|b| **b == c).count();
            let want = if c == b'~' {
                if run == 2 { 2 } else { 0 }
            } else {
                run.min(3)
            };
            if want > 0
                && opens(source, i, run, c)
                && let Some(close) = find_closer(source, i + run, c, want)
            {
                flush(out, plain_start, i);
                let mark = match (c, want) {
                    (b'~', _) => STRIKE,
                    (_, 1) => ITALIC,
                    (_, 2) => BOLD,
                    _ => BOLD | ITALIC,
                };
                // Delimiters beyond what this pair uses stay as text.
                let extra = run - want;
                let inner_start = i + want;
                let mut inner_style = style.clone();
                inner_style.marks |= mark;
                inline_into(&source[inner_start..close], &inner_style, out);
                let _ = extra;
                i = close + want;
                plain_start = i;
                continue;
            }
            i += run;
            continue;
        }
        i += source[i..].chars().next().map_or(1, char::len_utf8);
    }
    flush(out, plain_start, bytes.len());
}

/// For `<span style="color: red; background: yellow">…</span>` starting at
/// `open`: the text inside, the colours it names, and where it ends.
#[allow(clippy::type_complexity)]
fn span_after(source: &str, open: usize) -> Option<(Range<usize>, (Option<u8>, Option<u8>), usize)> {
    let tag_end = open + source[open..].find('>')?;
    let tag = &source[open + 5..tag_end];
    if !(tag.is_empty() || tag.starts_with([' ', '\t'])) || tag.contains('<') {
        return None;
    }
    // The closing tag that pairs with this one, past any spans inside.
    let mut depth = 1;
    let mut at = tag_end + 1;
    let close = loop {
        let next_open = source[at..].find("<span").map(|p| p + at);
        let next_close = source[at..].find("</span>").map(|p| p + at)?;
        match next_open {
            Some(o) if o < next_close => {
                depth += 1;
                at = o + 5;
            }
            _ => {
                depth -= 1;
                if depth == 0 {
                    break next_close;
                }
                at = next_close + 7;
            }
        }
    };
    let mut tint = (None, None);
    let style = tag.split_once("style=").map(|(_, rest)| {
        let quote = rest.chars().next().filter(|q| *q == '"' || *q == '\'');
        match quote {
            Some(q) => rest[1..].split(q).next().unwrap_or(""),
            None => rest.split_whitespace().next().unwrap_or(""),
        }
    });
    for declaration in style.unwrap_or("").split(';') {
        let Some((property, value)) = declaration.split_once(':') else { continue };
        let value = tint_named(value);
        match property.trim().to_ascii_lowercase().as_str() {
            "color" => tint.0 = Some(value),
            "background" | "background-color" => tint.1 = Some(value),
            _ => {}
        }
    }
    Some((tag_end + 1..close, tint, close + 7))
}

fn find_backtick_run(source: &str, from: usize, run: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let length = bytes[i..].iter().take_while(|b| **b == b'`').count();
            if length == run {
                return Some(i);
            }
            i += length;
        } else {
            i += 1;
        }
    }
    None
}

/// For `[text](url)` starting at `open`: where the text ends, the URL, and
/// where the whole link ends.
fn link_after(source: &str, open: usize) -> Option<(usize, String, usize)> {
    let bytes = source.as_bytes();
    let mut depth = 0;
    let mut i = open;
    let text_end = loop {
        match bytes.get(i)? {
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    break i;
                }
            }
            b'\n' if i > open && bytes.get(i - 1) == Some(&b'\n') => return None,
            _ => {}
        }
        i += 1;
    };
    if bytes.get(text_end + 1) != Some(&b'(') {
        return None;
    }
    let url_start = text_end + 2;
    let mut depth = 1;
    let mut j = url_start;
    while j < bytes.len() {
        match bytes[j] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            b'\n' => return None,
            _ => {}
        }
        j += 1;
    }
    if j >= bytes.len() {
        return None;
    }
    let mut url = source[url_start..j].trim();
    // A title after the URL is dropped.
    if let Some(space) = url.find(' ') {
        url = &url[..space];
    }
    let url = url.trim_start_matches('<').trim_end_matches('>').to_owned();
    Some((text_end, url, j + 1))
}

fn char_before(source: &str, at: usize) -> Option<char> {
    source[..at].chars().next_back()
}

fn char_after(source: &str, at: usize) -> Option<char> {
    source[at..].chars().next()
}

/// Whether a delimiter run can open emphasis.
fn opens(source: &str, at: usize, run: usize, c: u8) -> bool {
    let after = char_after(source, at + run);
    if after.is_none_or(char::is_whitespace) {
        return false;
    }
    // `_` inside a word is a plain character.
    c != b'_' || char_before(source, at).is_none_or(|b| !b.is_alphanumeric())
}

/// The start of the `want` delimiters that close emphasis opened before `from`.
fn find_closer(source: &str, from: usize, c: u8, want: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => {
                let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
                i = find_backtick_run(source, i + run, run).map_or(i + run, |close| close + run);
            }
            b if b == c => {
                let run = bytes[i..].iter().take_while(|b| **b == c).count();
                let before = char_before(source, i);
                let closes = i > from
                    && before.is_some_and(|b| !b.is_whitespace())
                    && (c != b'_' || char_after(source, i + run).is_none_or(|a| !a.is_alphanumeric()));
                if closes && run >= want && (c != b'~' || run == 2) {
                    // Of a longer run, the last delimiters close this pair.
                    return Some(i + run - want);
                }
                i += run;
            }
            _ => i += 1,
        }
    }
    None
}

// ---- Writing markdown ----

/// Writes a whole note.
pub fn serialize(blocks: &[Block]) -> String {
    serialize_with_starts(blocks).0
}

/// Writes a whole note, with where each block starts in it.
pub fn serialize_with_starts(blocks: &[Block]) -> (String, Vec<usize>) {
    let mut starts = Vec::with_capacity(blocks.len());
    let mut out = String::new();
    let mut empties = 0usize;
    let mut previous: Option<&Block> = None;
    // Widths of the list markers above, by nesting depth.
    let mut markers: Vec<usize> = Vec::new();
    for block in blocks {
        if block.is_empty_paragraph() {
            // Where its blank line is, roughly.
            starts.push(out.len() + if previous.is_some() { 2 + empties } else { empties });
            empties += 1;
            continue;
        }
        match previous {
            None => out.push_str(&"\n".repeat(empties)),
            Some(previous) => {
                let tight = previous.kind.is_list() && block.kind.is_list() && empties == 0;
                out.push_str(if tight { "\n" } else { "\n\n" });
                out.push_str(&"\n".repeat(empties));
            }
        }
        if !block.kind.is_list() || previous.is_none_or(|p| !p.kind.is_list()) || empties > 0 {
            markers.clear();
        }
        empties = 0;
        starts.push(out.len());
        out.push_str(&block_markdown(block, &mut markers));
        previous = Some(block);
    }
    if previous.is_some() {
        if empties > 0 {
            out.push_str("\n\n");
            out.push_str(&"\n".repeat(empties - 1));
        }
    } else {
        out.push_str(&"\n".repeat(empties.saturating_sub(1)));
    }
    for start in &mut starts {
        *start = (*start).min(out.len());
    }
    (out, starts)
}

fn block_markdown(block: &Block, markers: &mut Vec<usize>) -> String {
    if block.kind.is_list() {
        // Keep the widths of the markers this item nests under.
        let depth = (block.indent as usize).min(markers.len());
        markers.truncate(depth);
    }
    if let Some(source) = &block.source {
        if block.kind.is_list() {
            let marker = item_of(source.lines().next().unwrap_or("")).map_or(2, |item| item.width);
            markers.push(marker);
        }
        return source.clone();
    }
    match &block.kind {
        Kind::Paragraph => escape_line_starts(&inline_markdown(&block.text)),
        Kind::Heading(level) => {
            format!("{} {}", "#".repeat(*level as usize), inline_markdown(&block.text).replace('\n', " "))
        }
        Kind::Bullet | Kind::Numbered(_) | Kind::Todo(_) => {
            let pad: usize = markers.iter().sum();
            let marker = match &block.kind {
                Kind::Numbered(n) => format!("{n}. "),
                Kind::Todo(true) => "- [x] ".to_owned(),
                Kind::Todo(false) => "- [ ] ".to_owned(),
                _ => "- ".to_owned(),
            };
            let width = if matches!(block.kind, Kind::Todo(_)) { 2 } else { marker.len() };
            markers.push(width);
            let text = escape_line_starts(&inline_markdown(&block.text));
            let mut out = format!("{}{marker}", " ".repeat(pad));
            for (i, line) in text.split('\n').enumerate() {
                if i > 0 {
                    out.push('\n');
                    out.push_str(&" ".repeat(pad + width));
                }
                out.push_str(line);
            }
            out
        }
        Kind::Quote => {
            let text = escape_line_starts(&inline_markdown(&block.text));
            text.split('\n').map(|line| if line.is_empty() { ">".to_owned() } else { format!("> {line}") }).collect::<Vec<_>>().join("\n")
        }
        Kind::Code(language) => {
            let longest = longest_run(&block.text.text, '`');
            let fence = "`".repeat(longest.max(2) + 1);
            format!("{fence}{language}\n{}\n{fence}", block.text.text)
        }
        Kind::Divider => "---".to_owned(),
        Kind::Embed { url, alt } if url.starts_with("wiki:") => {
            let bar = if alt.is_empty() { "" } else { "|" };
            format!("![[{}{bar}{alt}]]", &url["wiki:".len()..])
        }
        Kind::Media { url, alt } | Kind::Embed { url, alt } => {
            format!("![{}]({})", alt.replace('[', "\\[").replace(']', "\\]"), url.replace(' ', "%20"))
        }
        Kind::Raw => block.text.text.clone(),
        Kind::Math => format!("$$\n{}\n$$", block.text.text.trim()),
    }
}

fn longest_run(text: &str, ch: char) -> usize {
    let mut longest = 0;
    let mut current = 0;
    for c in text.chars() {
        if c == ch {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    longest
}

/// Escapes what would start a block of its own at the start of a line.
fn escape_line_starts(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let needs = heading_of(line).is_some()
                || is_divider(line)
                || item_of(line).is_some()
                || line.starts_with('>')
                || fence_of(line).is_some();
            if !needs {
                return line.to_owned();
            }
            match line.find(|c: char| !c.is_ascii_digit()) {
                // "1. x": the dot is what makes it a list.
                Some(at) if at > 0 => format!("{}\\{}", &line[..at], &line[at..]),
                _ => format!("\\{line}"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Escapes characters of plain text that markdown would read as syntax; in
/// the text of a link a bracket could also end it.
fn escape_text(text: &str, in_link: bool, out: &mut String) {
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let before = if i > 0 { Some(chars[i - 1]) } else { None };
        let after = chars.get(i + 1).copied();
        let escape = match c {
            '\\' | '*' | '`' | '[' => true,
            ']' => in_link,
            // Inside a word, `_` is a letter.
            '_' => !(before.is_some_and(char::is_alphanumeric) && after.is_some_and(char::is_alphanumeric)),
            '~' => after == Some('~') || before == Some('~'),
            '<' => after.is_some_and(|a| a.is_ascii_alphabetic() || a == '/' || a == '!'),
            // A `$` before a non-space could open a formula.
            '$' => after.is_some_and(|a| !a.is_whitespace()),
            _ => false,
        };
        if escape {
            out.push('\\');
        }
        out.push(c);
    }
}

/// Moves emphasis off the spaces at its ends: markdown does not allow
/// `** bold**`.
fn tidy_marks(text: &Rich) -> Rich {
    let mut tidy = text.clone();
    for mark in [BOLD, ITALIC, STRIKE, MATH] {
        let mut i = 0;
        while i < tidy.len() {
            if !tidy.styles[i].has(mark) {
                i += 1;
                continue;
            }
            let start = i;
            while i < tidy.len() && tidy.styles[i].has(mark) {
                i += 1;
            }
            let segment = &tidy.text[start..i];
            let lead = segment.len() - segment.trim_start().len();
            let trail = segment.len() - segment.trim_end().len();
            if lead == segment.len() {
                tidy.set_mark(start..i, mark, false);
                continue;
            }
            tidy.set_mark(start..start + lead, mark, false);
            tidy.set_mark(i - trail..i, mark, false);
        }
    }
    tidy
}

#[derive(Clone, PartialEq)]
enum Wrapper {
    Link(Arc<str>),
    /// Text and highlight colours, as places in [`TINTS`].
    Tint(u8, u8),
    Mark(u8),
}

fn wrappers(style: &Style) -> Vec<Wrapper> {
    let mut list = Vec::new();
    if let Some(link) = &style.link {
        list.push(Wrapper::Link(link.clone()));
    }
    if style.color != 0 || style.highlight != 0 {
        list.push(Wrapper::Tint(style.color, style.highlight));
    }
    for mark in [BOLD, ITALIC, STRIKE, UNDERLINE] {
        if style.has(mark) {
            list.push(Wrapper::Mark(mark));
        }
    }
    list
}

fn open_wrapper(wrapper: &Wrapper, out: &mut String) {
    match wrapper {
        Wrapper::Link(_) => out.push('['),
        Wrapper::Tint(color, highlight) => {
            let name = |ix: &u8| TINTS.get(*ix as usize - 1).copied().unwrap_or("grey");
            let mut parts = Vec::new();
            if *color != 0 {
                parts.push(format!("color: {}", name(color)));
            }
            if *highlight != 0 {
                parts.push(format!("background: {}", name(highlight)));
            }
            out.push_str(&format!("<span style=\"{}\">", parts.join("; ")));
        }
        Wrapper::Mark(BOLD) => out.push_str("**"),
        Wrapper::Mark(ITALIC) => out.push('*'),
        Wrapper::Mark(STRIKE) => out.push_str("~~"),
        Wrapper::Mark(_) => out.push_str("<u>"),
    }
}

fn close_wrapper(wrapper: &Wrapper, out: &mut String) {
    match wrapper {
        Wrapper::Link(url) => {
            out.push_str("](");
            out.push_str(url);
            out.push(')');
        }
        Wrapper::Tint(..) => out.push_str("</span>"),
        Wrapper::Mark(BOLD) => out.push_str("**"),
        Wrapper::Mark(ITALIC) => out.push('*'),
        Wrapper::Mark(STRIKE) => out.push_str("~~"),
        Wrapper::Mark(_) => out.push_str("</u>"),
    }
}

/// Writes styled text as inline markdown.
pub fn inline_markdown(text: &Rich) -> String {
    let text = tidy_marks(text);
    let mut out = String::new();
    let mut open: Vec<Wrapper> = Vec::new();
    let runs = text.runs();
    let mut r = 0;
    while r < runs.len() {
        // A wiki link is written whole, as `[[Title]]` or `[[Title|shown]]`.
        if let Some(target) = runs[r].1.link.as_deref().and_then(|link| link.strip_prefix("wiki:")) {
            let link = runs[r].1.link.clone();
            let start = runs[r].0.start;
            let mut end = runs[r].0.end;
            while r + 1 < runs.len() && runs[r + 1].1.link == link {
                r += 1;
                end = runs[r].0.end;
            }
            while let Some(wrapper) = open.pop() {
                close_wrapper(&wrapper, &mut out);
            }
            let shown = &text.text[start..end];
            if shown == target {
                out.push_str(&format!("[[{target}]]"));
            } else {
                out.push_str(&format!("[[{target}|{shown}]]"));
            }
            r += 1;
            continue;
        }
        let (range, style) = (&runs[r].0, runs[r].1);
        let wanted = wrappers(style);
        let common = open.iter().zip(&wanted).take_while(|(a, b)| a == b).count();
        while open.len() > common {
            let wrapper = open.pop().expect("open wrapper");
            close_wrapper(&wrapper, &mut out);
        }
        for wrapper in &wanted[common..] {
            open_wrapper(wrapper, &mut out);
            open.push(wrapper.clone());
        }
        let segment = &text.text[range.clone()];
        if style.has(MATH) {
            out.push('$');
            let mut escaped = false;
            for c in segment.chars() {
                // A `$` would end the formula.
                if c == '$' && !escaped {
                    out.push('\\');
                }
                escaped = c == '\\' && !escaped;
                out.push(c);
            }
            out.push('$');
        } else if style.has(CODE) {
            let ticks = "`".repeat(longest_run(segment, '`') + 1);
            let pad = if segment.starts_with('`') || segment.ends_with('`') { " " } else { "" };
            out.push_str(&format!("{ticks}{pad}{segment}{pad}{ticks}"));
        } else {
            escape_text(segment, style.link.is_some(), &mut out);
        }
        r += 1;
    }
    while let Some(wrapper) = open.pop() {
        close_wrapper(&wrapper, &mut out);
    }
    out
}

// ---- Typing shortcuts ----

/// What typing `prefix` at the start of a paragraph turns it into.
pub fn block_shortcut(prefix: &str) -> Option<Kind> {
    let marker = prefix.strip_suffix(' ')?;
    Some(match marker {
        "#" | "##" | "###" | "####" | "#####" | "######" => Kind::Heading(marker.len() as u8),
        "-" | "*" | "+" => Kind::Bullet,
        "[]" | "[ ]" | "-[]" | "- []" | "- [ ]" => Kind::Todo(false),
        "[x]" | "- [x]" => Kind::Todo(true),
        ">" => Kind::Quote,
        "```" => Kind::Code(String::new()),
        "$$" => Kind::Math,
        _ => {
            let number = marker.strip_suffix(['.', ')'])?;
            if number.is_empty() || number.len() > 9 || !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Kind::Numbered(number.parse().ok()?)
        }
    })
}

/// An inline shortcut completed by the text just typed before `caret`: the
/// range it covers, the range of its content, and the style to give it.
pub struct InlineShortcut {
    pub whole: Range<usize>,
    pub content: Range<usize>,
    pub mark: u8,
    pub link: Option<String>,
}

pub fn inline_shortcut(text: &Rich, caret: usize) -> Option<InlineShortcut> {
    let before = &text.text[..caret];
    let plain = |range: Range<usize>| text.styles[range].iter().all(|style| !style.has(CODE) && !style.has(MATH));
    // `[[Title]]` makes a link to a page.
    if before.ends_with("]]") {
        let open = before[..before.len() - 2].rfind("[[")?;
        let inner = &before[open + 2..before.len() - 2];
        if inner.trim().is_empty() || inner.contains('\n') || !plain(open..caret) {
            return None;
        }
        let (target, _) = inner.split_once('|').unwrap_or((inner, inner));
        return Some(InlineShortcut {
            whole: open..caret,
            content: open + 2..open + 2 + inner.len(),
            mark: 0,
            link: Some(format!("wiki:{}", target.trim())),
        });
    }
    // `[text](url)` makes a link.
    if before.ends_with(')') {
        let open = before.rfind('[')?;
        let (text_end, url, end) = link_after(before, open)?;
        if end != caret || url.is_empty() || !plain(open..caret) {
            return None;
        }
        return Some(InlineShortcut { whole: open..caret, content: open + 1..text_end, mark: 0, link: Some(url) });
    }
    for (delimiter, mark) in
        [("**", BOLD), ("__", BOLD), ("~~", STRIKE), ("`", CODE), ("$", MATH), ("*", ITALIC), ("_", ITALIC)]
    {
        if !before.ends_with(delimiter) {
            continue;
        }
        let close = caret - delimiter.len();
        let search = &before[..close];
        let open = search.rfind(delimiter)?;
        let content = open + delimiter.len()..close;
        let inner = &before[content.clone()];
        if inner.is_empty() || inner.starts_with(' ') || inner.ends_with(' ') || inner.contains('\n') {
            return None;
        }
        // `**` must not be read as two `*`, nor `*` as half of `**`.
        let single = delimiter.len() == 1;
        let ch = delimiter.as_bytes()[0];
        if single && mark != CODE && mark != MATH {
            let bytes = before.as_bytes();
            if (open > 0 && bytes[open - 1] == ch) || bytes.get(open + 1) == Some(&ch) || inner.ends_with(ch as char) {
                return None;
            }
        }
        if mark == ITALIC && delimiter == "_" && before[..open].chars().next_back().is_some_and(char::is_alphanumeric) {
            return None;
        }
        if !plain(open..caret) {
            return None;
        }
        return Some(InlineShortcut { whole: open..caret, content, mark, link: None });
    }
    None
}

// ---- Positions ----

/// For styled text, where each visible byte offset lands in its markdown,
/// as written by [`inline_markdown`]. Approximate where escapes or
/// delimiters are crossed; used to keep the caret steady across rewrites.
pub fn visible_to_source(text: &Rich, offset: usize) -> usize {
    inline_markdown(&text.slice(0..offset.min(text.len()))).len()
}

/// The words of some markdown, without its formatting, on one line.
pub fn plain(markdown: &str) -> String {
    let blocks = parse(markdown);
    let words = blocks.iter().flat_map(|block| block.text.text.split_whitespace());
    words.collect::<Vec<_>>().join(" ")
}

/// Where `offset` of a block's text is in `source`, the block's own
/// markdown. Only near enough where the markdown was not written by us, but
/// it always grows with `offset`, so [`source_to_visible`] finds the way back.
pub fn visible_in_block(block: &Block, source: &str, offset: usize) -> usize {
    let text = &block.text;
    let offset = offset.min(text.len());
    let first_line = source.split('\n').next().unwrap_or_default().len();
    let at = match &block.kind {
        // The text begins under the opening fence.
        Kind::Code(_) | Kind::Math => first_line + 1 + offset,
        Kind::Raw => offset,
        kind => {
            let first_end = text.text.find('\n').unwrap_or(text.len());
            let marker = first_line.saturating_sub(visible_to_source(text, first_end));
            // What the block's further lines begin with.
            let margin = match kind {
                Kind::Quote => 2,
                Kind::Todo(_) => marker.saturating_sub(4),
                _ if kind.is_list() => marker,
                _ => 0,
            };
            marker + visible_to_source(text, offset) + margin * text.text[..offset].matches('\n').count()
        }
    };
    at.min(source.len())
}

/// Which offset of a block's text is at `at` in `source`, its markdown.
pub fn source_to_visible(block: &Block, source: &str, at: usize) -> usize {
    let text = &block.text.text;
    let offsets: Vec<usize> = text.char_indices().map(|(offset, _)| offset).chain([text.len()]).collect();
    let ix = offsets.partition_point(|offset| visible_in_block(block, source, *offset) < at);
    offsets.get(ix).copied().unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_in_the_text_are_found_in_the_markdown_and_back() {
        let text = "# A title\n\nSome *text*, **bold** and [a link](https://x.y/z) here.\nSecond line.\n\n- one\n- Привет\n  - nested\n1. first\n- [ ] task\n\n> quote\n> more\n\n```rust\nlet x = 1;\n\nx\n```\n\n$$\na + b\n$$\n\n| a | b |\n|---|---|\n| 1 | 2 |";
        let blocks = parse(text);
        let (written, starts) = serialize_with_starts(&blocks);
        assert_eq!(written, text);
        for (ix, block) in blocks.iter().enumerate().filter(|(_, block)| block.kind.has_text()) {
            let end = starts.get(ix + 1).copied().unwrap_or(text.len());
            let source = text[starts[ix]..end].trim_end_matches('\n');
            let shown = &block.text.text;
            for (offset, c) in shown.char_indices() {
                let at = visible_in_block(block, source, offset);
                assert_eq!(source_to_visible(block, source, at), offset, "{:?} at {offset}", block.kind);
                // Outside of styled text it is the very same character.
                if block.text.styles[offset] == Style::default() && c != '\n' && !shown[..offset].contains("text") {
                    assert_eq!(source[at..].chars().next(), Some(c), "{:?} at {offset}", block.kind);
                }
            }
            let last = visible_in_block(block, source, shown.len());
            assert_eq!(source_to_visible(block, source, last), shown.len());
        }
    }

    fn kinds(text: &str) -> Vec<Kind> {
        parse(text).into_iter().map(|block| block.kind).collect()
    }

    fn fresh(mut blocks: Vec<Block>) -> Vec<Block> {
        for block in &mut blocks {
            block.source = None;
        }
        blocks
    }

    #[test]
    fn media_lines_are_blocks_of_their_own() {
        let text = "Before\n![My clip](/api/blobs/abc/clip.mp4)\n\n![a [b]](/api/blobs/x/a.png)";
        let blocks = parse(text);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[1].kind, Kind::Media { url: "/api/blobs/abc/clip.mp4".into(), alt: "My clip".into() });
        assert!(matches!(&blocks[2].kind, Kind::Media { alt, .. } if alt == "a [b]"));
        let fresh: Vec<Block> = blocks.into_iter().map(|mut b| { b.source = None; b }).collect();
        assert_eq!(serialize(&fresh), "Before\n\n![My clip](/api/blobs/abc/clip.mp4)\n\n![a \\[b\\]](/api/blobs/x/a.png)");
        // Text around an image keeps it inline.
        assert_eq!(parse("see ![x](y.png) here")[0].kind, Kind::Paragraph);
    }

    #[test]
    fn embedded_pages_are_blocks() {
        let text = "Before\n![[Plan#Goals]]\nAfter ![[Plan]] here\n\n![[ Plan | shown ]]\n\n![My plan](page:abc)";
        let blocks = parse(text);
        let embed = |url: &str, alt: &str| Kind::Embed { url: url.into(), alt: alt.into() };
        assert_eq!(blocks[1].kind, embed("wiki:Plan#Goals", ""));
        assert_eq!(blocks[2].kind, Kind::Paragraph);
        assert_eq!(blocks[3].kind, embed("wiki:Plan", "shown"));
        assert_eq!(blocks[4].kind, embed("page:abc", "My plan"));
        // Written back as it was, and in the usual form when made anew.
        assert_eq!(serialize(&parse("![[ Plan | shown ]]")), "![[ Plan | shown ]]");
        let fresh: Vec<Block> = blocks.into_iter().map(|b| Block { source: None, ..b }).collect();
        assert_eq!(
            serialize(&fresh),
            "Before\n\n![[Plan#Goals]]\n\nAfter ![[Plan]] here\n\n![[Plan|shown]]\n\n![My plan](page:abc)"
        );
        for other in ["![[]]", "![[#Part]]", "![[A]] ![[B]]", "x ![[A]]"] {
            assert!(!matches!(parse(other)[0].kind, Kind::Embed { .. }), "{other}");
        }
    }

    #[test]
    fn blocks_are_read() {
        let text = "# Title\n\nSome *text* here.\n\n- one\n- two\n  - nested\n1. first\n- [ ] task\n- [x] done\n\n> quote\n\n```rust\nfn main() {}\n\nlet x = 1;\n```\n\n---\n\n| a | b |\n|---|---|\n| 1 | 2 |";
        assert_eq!(
            kinds(text),
            vec![
                Kind::Heading(1),
                Kind::Paragraph,
                Kind::Bullet,
                Kind::Bullet,
                Kind::Bullet,
                Kind::Numbered(1),
                Kind::Todo(false),
                Kind::Todo(true),
                Kind::Quote,
                Kind::Code("rust".into()),
                Kind::Divider,
                Kind::Raw,
            ]
        );
        let blocks = parse(text);
        assert_eq!(blocks[4].indent, 1);
        assert_eq!(blocks[9].text.text, "fn main() {}\n\nlet x = 1;");
        // Unchanged blocks are written back exactly.
        assert_eq!(serialize(&blocks), text);
    }

    #[test]
    fn written_markdown_reads_back_the_same() {
        let text = "# Title\n\nSome **bold** and *it* and `code` and ~~gone~~ and [a link](https://x.y) and [[Other page]].\n\n- one\n- two\n  - nested\n\n1. first\n2. second\n\n- [ ] task\n\n> quote\n> more\n\n```\ncode\n```\n\n---";
        let blocks = fresh(parse(text));
        let written = serialize(&blocks);
        let again = fresh(parse(&written));
        assert_eq!(fresh(again.clone()).iter().map(|b| &b.kind).collect::<Vec<_>>(), blocks.iter().map(|b| &b.kind).collect::<Vec<_>>());
        for (a, b) in again.iter().zip(&blocks) {
            assert_eq!(a.text, b.text);
            assert_eq!(a.indent, b.indent);
        }
        assert_eq!(serialize(&again), written);
    }

    #[test]
    fn empty_paragraphs_survive_as_blank_lines() {
        for count in 0..4 {
            let mut blocks = vec![Block::new(Kind::Paragraph, Rich::plain("a"))];
            blocks.extend(std::iter::repeat_n(Block::paragraph(), count));
            blocks.push(Block::new(Kind::Paragraph, Rich::plain("b")));
            blocks.extend(std::iter::repeat_n(Block::paragraph(), count));
            let written = serialize(&blocks);
            assert_eq!(fresh(parse(&written)), blocks, "{count} empty paragraphs: {written:?}");
        }
        assert_eq!(serialize(&[Block::paragraph()]), "");
        assert_eq!(parse("").len(), 1);
        let two = vec![Block::paragraph(), Block::paragraph()];
        assert_eq!(fresh(parse(&serialize(&two))), two);
        // A single trailing newline is just the end of the last line.
        assert_eq!(parse("text\n").len(), 1);
    }

    #[test]
    fn inline_styles_are_read() {
        let rich = parse_inline("a **b** *c* ***d*** `e*` ~~f~~ [g](http://h) [[I|i]] snake_case \\*j\\* <u>k</u>");
        let style_of = |needle: &str| {
            let at = rich.text.find(needle).expect(needle);
            rich.styles[at].clone()
        };
        assert_eq!(rich.text, "a b c d e* f g i snake_case *j* k");
        assert_eq!(style_of("b").marks, BOLD);
        assert_eq!(style_of("c").marks, ITALIC);
        assert_eq!(style_of("d").marks, BOLD | ITALIC);
        assert_eq!(style_of("e*").marks, CODE);
        assert_eq!(style_of("f").marks, STRIKE);
        assert_eq!(style_of("g").link.as_deref(), Some("http://h"));
        assert_eq!(style_of("i ").link.as_deref(), Some("wiki:I"));
        assert_eq!(style_of("snake").marks, 0);
        assert_eq!(style_of("*j").marks, 0);
        assert_eq!(rich.styles[rich.text.rfind('k').unwrap()].marks, UNDERLINE);
        // Nothing to close: the delimiter is text.
        assert_eq!(parse_inline("2 * 3 and **open").text, "2 * 3 and **open");
        assert_eq!(parse_inline("**a *b***").text, "a b");
    }

    #[test]
    fn styled_text_is_written_and_escaped() {
        let mut rich = Rich::plain("plain *star* bold snake_case _x");
        let at = rich.text.find("bold").unwrap();
        rich.set_mark(at..at + 4, BOLD, true);
        let written = inline_markdown(&rich);
        assert_eq!(written, "plain \\*star\\* **bold** snake_case \\_x");
        assert_eq!(parse_inline(&written), rich);

        // Emphasis does not start or end on a space.
        let mut spaced = Rich::plain("a bold b");
        spaced.set_mark(1..7, BOLD, true);
        assert_eq!(inline_markdown(&spaced), "a **bold** b");

        // A paragraph that looks like a list or heading is escaped.
        let block = Block::new(Kind::Paragraph, Rich::plain("# not a heading\n- not a list\n1. not numbered"));
        let written = serialize(&[block.clone()]);
        assert_eq!(fresh(parse(&written)), vec![block]);
    }

    #[test]
    fn shortcuts_are_recognised() {
        assert_eq!(block_shortcut("# "), Some(Kind::Heading(1)));
        assert_eq!(block_shortcut("### "), Some(Kind::Heading(3)));
        assert_eq!(block_shortcut("- "), Some(Kind::Bullet));
        assert_eq!(block_shortcut("12. "), Some(Kind::Numbered(12)));
        assert_eq!(block_shortcut("[] "), Some(Kind::Todo(false)));
        assert_eq!(block_shortcut("> "), Some(Kind::Quote));
        assert_eq!(block_shortcut("hello "), None);
        assert_eq!(block_shortcut("#"), None);

        let check = |text: &str| inline_shortcut(&Rich::plain(text), text.len()).map(|s| (s.mark, s.content, s.link));
        assert_eq!(check("say **hi**"), Some((BOLD, 6..8, None)));
        assert_eq!(check("say *hi*"), Some((ITALIC, 5..7, None)));
        assert_eq!(check("say `x`"), Some((CODE, 5..6, None)));
        assert_eq!(check("say ~~x~~"), Some((STRIKE, 6..7, None)));
        assert_eq!(check("see [[Plan]]"), Some((0, 6..10, Some("wiki:Plan".into()))));
        assert_eq!(check("see [site](https://a.b)"), Some((0, 5..9, Some("https://a.b".into()))));
        assert_eq!(check("say **hi*"), None);
        assert_eq!(check("2 * 3 *"), None);
        assert_eq!(check("snake_case_"), None);
    }

    #[test]
    fn formulas_are_read_and_written() {
        let rich = parse_inline(r"**$a$** and $\pi r^2$ costs $5 or \$x");
        assert_eq!(rich.text, r"a and \pi r^2 costs $5 or $x");
        let at = |text: &str| rich.text.find(text).unwrap();
        assert!(rich.styles[0].has(MATH) && rich.styles[0].has(BOLD));
        assert!(rich.styles[at("pi")].has(MATH));
        assert!(!rich.styles[at("costs")].has(MATH));
        assert!(!rich.styles[at("5")].has(MATH) && !rich.styles[at("x")].has(MATH));
        assert_eq!(parse_inline(&inline_markdown(&rich)), rich);
        assert_eq!(parse_inline("$x$5").text, "$x$5");
        assert_eq!(parse_inline("not $ x$").text, "not $ x$");

        let blocks = parse("Before\n$$\n\\int_0^1 x\\,dx\n$$\nAfter\n\n$$ e^{i\\pi} = -1 $$\n\n$$a\n+ b$$");
        let kinds: Vec<&Kind> = blocks.iter().map(|b| &b.kind).collect();
        assert_eq!(kinds, [&Kind::Paragraph, &Kind::Math, &Kind::Paragraph, &Kind::Math, &Kind::Math]);
        assert_eq!(blocks[1].text.text, "\\int_0^1 x\\,dx");
        assert_eq!(blocks[3].text.text, "e^{i\\pi} = -1");
        assert_eq!(blocks[4].text.text, "a\n+ b");
        let written = serialize(&blocks);
        assert!(written.contains("$$\n\\int_0^1 x\\,dx\n$$"), "{written}");
        assert_eq!(parse(&written).iter().map(|b| b.kind.clone()).collect::<Vec<_>>(), blocks.iter().map(|b| b.kind.clone()).collect::<Vec<_>>());
        // A paragraph that starts with `$$` stays one.
        let literal = vec![Block::new(Kind::Paragraph, Rich::plain("$$ costs"))];
        assert_eq!(parse(&serialize(&literal))[0].kind, Kind::Paragraph);
    }

    #[test]
    fn a_mention_keeps_its_name_whatever_is_in_it() {
        for name in ["@Ann", "@Ann [ops] *lead*", "@a_b_c \\ d"] {
            let mut block = Block::paragraph();
            block.text.push(name, &Style { link: Some("user:a1".into()), ..Style::default() });
            block.text.push(" look", &Style::default());
            let markdown = serialize(&[block]);
            let named = clown_core::links::mentions(&markdown);
            assert_eq!(named.len(), 1, "{markdown}");
            assert_eq!((named[0].0.as_str(), named[0].1.start), ("a1", 0));
            let again = &parse(&markdown)[0].text;
            assert_eq!(again.text, format!("{name} look"));
            assert_eq!(again.link_at(0).unwrap(), (0..name.len(), "user:a1".into()));
        }
    }

    #[test]
    fn dollars_typed_around_text_make_a_formula() {
        let text = Rich::plain("so $x^2$");
        let shortcut = inline_shortcut(&text, text.len()).expect("a formula");
        assert_eq!((shortcut.mark, &text.text[shortcut.content]), (MATH, "x^2"));
        assert!(inline_shortcut(&Rich::plain("$5 and $"), 8).is_none());
        assert_eq!(block_shortcut("$$ "), Some(Kind::Math));
    }

    #[test]
    fn coloured_text_is_read_and_written() {
        let rich = parse_inline(r#"Some <span style="color: red">red **bold**</span> and <span style="color: blue; background: yellow">marked</span>."#);
        assert_eq!(rich.text, "Some red bold and marked.");
        let at = |text: &str| rich.text.find(text).unwrap();
        assert_eq!((rich.styles[at("red")].color, rich.styles[at("red")].highlight), (1, 0));
        assert!(rich.styles[at("bold")].has(BOLD) && rich.styles[at("bold")].color == 1);
        assert_eq!((rich.styles[at("marked")].color, rich.styles[at("marked")].highlight), (6, 3));
        assert_eq!(rich.styles[at("and")].color, 0);
        let written = inline_markdown(&rich);
        assert_eq!(parse_inline(&written), rich);
        assert_eq!(
            written,
            r#"Some <span style="color: red">red **bold**</span> and <span style="color: blue; background: yellow">marked</span>."#
        );
        // A span naming no colour of ours keeps its text.
        assert_eq!(parse_inline(r#"<span class="x">plain</span>"#).text, "plain");
        // Text that only looks like a tag stays text.
        let literal = Rich::plain("a <span> b");
        assert_eq!(parse_inline(&inline_markdown(&literal)), literal);
    }

    #[test]
    fn nested_lists_keep_their_depth() {
        let blocks = vec![
            Block::new(Kind::Numbered(1), Rich::plain("one")),
            Block { indent: 1, ..Block::new(Kind::Bullet, Rich::plain("inner")) },
            Block { indent: 2, ..Block::new(Kind::Todo(false), Rich::plain("deep")) },
            Block::new(Kind::Numbered(2), Rich::plain("two")),
        ];
        let written = serialize(&blocks);
        assert_eq!(written, "1. one\n   - inner\n     - [ ] deep\n2. two");
        assert_eq!(fresh(parse(&written)), blocks);
    }
}
