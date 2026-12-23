//! Link syntax in note bodies.
//!
//! Two forms point at another page:
//!
//! - `[[Title]]`, `[[Title|shown text]]`, `[[Title#Heading]]` — Obsidian-style,
//!   resolved by title inside the organization.
//! - `[shown text](page:ID)` — a plain markdown link to a page id, which
//!   survives renames without rewriting.
//!
//! A third names a person: `[@Ann](user:ID)`, a mention. The name is the one
//! they had when it was written; the id is what counts.
//!
//! Links inside fenced code blocks and inline code are ignored.

use std::ops::Range;

use crate::model::Id;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    Title(String),
    Id(Id),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedLink {
    pub target: LinkTarget,
    /// Display text, when the link gives one.
    pub alias: Option<String>,
    /// Byte range of the whole link in the source.
    pub start: usize,
    pub end: usize,
}

/// The URL scheme of markdown links that point at a page id.
pub const PAGE_SCHEME: &str = "page:";

/// The URL scheme of mentions: links that point at a person's id.
pub const USER_SCHEME: &str = "user:";

/// Finds every page link in `markdown`, in source order.
pub fn parse_links(markdown: &str) -> Vec<ParsedLink> {
    scan(markdown, |start| {
        let link = if markdown[start..].starts_with("[[") {
            parse_wikilink(markdown, start)?
        } else {
            parse_page_link(markdown, start)?
        };
        Some((link.end, link))
    })
}

/// The ids of the people named in `markdown` and where, in source order.
pub fn mentions(markdown: &str) -> Vec<(Id, Range<usize>)> {
    // Most notes name nobody, and this is asked after every edit.
    if !markdown.contains("](user:") {
        return Vec::new();
    }
    scan(markdown, |start| parse_mention(markdown, start).map(|(id, end)| (end, (id, start..end))))
}

/// The line of `markdown` that first names `user_id`.
pub fn mention_line<'a>(markdown: &'a str, user_id: &str) -> Option<&'a str> {
    let (_, range) = mentions(markdown).into_iter().find(|(id, _)| id == user_id)?;
    let start = markdown[..range.start].rfind('\n').map_or(0, |at| at + 1);
    let end = markdown[range.end..].find('\n').map_or(markdown.len(), |at| range.end + at);
    Some(markdown[start..end].trim())
}

/// Goes through `markdown` outside code and asks `read` at every `[` what
/// starts there: where it ends, and what it is.
fn scan<T>(markdown: &str, read: impl Fn(usize) -> Option<(usize, T)>) -> Vec<T> {
    let bytes = markdown.as_bytes();
    let mut links = Vec::new();
    let mut i = 0;
    let mut line_start = true;
    let mut fence: Option<(u8, usize)> = None;

    while i < bytes.len() {
        if line_start {
            line_start = false;
            // A fenced code block opens and closes with a run of ``` or ~~~
            // at the start of a line (up to three spaces of indent).
            let mut j = i;
            while j < bytes.len() && j - i < 3 && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'`' || bytes[j] == b'~') {
                let ch = bytes[j];
                let run = bytes[j..].iter().take_while(|&&c| c == ch).count();
                if run >= 3 {
                    match fence {
                        None => fence = Some((ch, run)),
                        Some((open, len)) if open == ch && run >= len => fence = None,
                        _ => {}
                    }
                    i = line_end(bytes, j);
                    continue;
                }
            }
        }
        if fence.is_some() {
            i = line_end(bytes, i);
            if i < bytes.len() {
                i += 1;
                line_start = true;
            }
            continue;
        }
        match bytes[i] {
            b'\n' => {
                line_start = true;
                i += 1;
            }
            b'\\' => i += 2,
            b'`' => {
                // Inline code: skip to the matching run of backticks on this line.
                let run = bytes[i..].iter().take_while(|&&c| c == b'`').count();
                let end = line_end(bytes, i);
                let mut j = i + run;
                let mut closed = None;
                while j < end {
                    if bytes[j] == b'`' {
                        let r = bytes[j..end].iter().take_while(|&&c| c == b'`').count();
                        if r == run {
                            closed = Some(j + r);
                            break;
                        }
                        j += r;
                    } else {
                        j += 1;
                    }
                }
                i = closed.unwrap_or(i + run);
            }
            b'[' => {
                if let Some((end, link)) = read(i) {
                    i = end;
                    links.push(link);
                } else {
                    i += if bytes.get(i + 1) == Some(&b'[') { 2 } else { 1 };
                }
            }
            _ => i += 1,
        }
    }
    links
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(bytes.len(), |p| from + p)
}

fn parse_wikilink(src: &str, start: usize) -> Option<ParsedLink> {
    let bytes = src.as_bytes();
    let end_line = line_end(bytes, start);
    let inner_start = start + 2;
    let close = src[inner_start..end_line].find("]]")? + inner_start;
    let inner = &src[inner_start..close];
    if inner.contains('[') {
        return None;
    }
    let (target, alias) = match inner.split_once('|') {
        Some((t, a)) => (t, Some(a.trim().to_owned()).filter(|a| !a.is_empty())),
        None => (inner, None),
    };
    // `[[Title#Heading]]` points at the page; the heading is not a relation.
    let title = target.split('#').next().unwrap_or("").trim();
    if title.is_empty() {
        return None;
    }
    Some(ParsedLink {
        target: LinkTarget::Title(title.to_owned()),
        alias,
        start,
        end: close + 2,
    })
}

/// The bracket that ends the text of a link starting at `start`; one in the
/// text itself is written with a backslash.
fn text_end(bytes: &[u8], start: usize, end_line: usize) -> Option<usize> {
    let mut at = start + 1;
    while at < end_line && bytes[at] != b']' {
        at += if bytes[at] == b'\\' { 2 } else { 1 };
    }
    (at < end_line).then_some(at)
}

fn parse_page_link(src: &str, start: usize) -> Option<ParsedLink> {
    let bytes = src.as_bytes();
    let end_line = line_end(bytes, start);
    let text_end = text_end(bytes, start, end_line)?;
    if bytes.get(text_end + 1) != Some(&b'(') {
        return None;
    }
    let url_start = text_end + 2;
    let url_end = src[url_start..end_line].find(')')? + url_start;
    let id = src[url_start..url_end].trim().strip_prefix(PAGE_SCHEME)?.trim();
    if id.is_empty() || id.contains(char::is_whitespace) {
        return None;
    }
    let text = src[start + 1..text_end].trim();
    Some(ParsedLink {
        target: LinkTarget::Id(id.to_owned()),
        alias: Some(text.to_owned()).filter(|t| !t.is_empty()),
        start,
        end: url_end + 1,
    })
}

/// The person a mention starting at `start` names, and where it ends.
fn parse_mention(src: &str, start: usize) -> Option<(Id, usize)> {
    let bytes = src.as_bytes();
    let end_line = line_end(bytes, start);
    let at = text_end(bytes, start, end_line)?;
    let id_start = at + 2 + USER_SCHEME.len();
    if !src.get(at + 1..end_line)?.strip_prefix('(')?.starts_with(USER_SCHEME) {
        return None;
    }
    let id_end = src[id_start..end_line].find(')')? + id_start;
    let id = &src[id_start..id_end];
    (!id.is_empty() && !id.contains(char::is_whitespace)).then(|| (id.to_owned(), id_end + 1))
}

/// Titles are matched without regard to case or surrounding whitespace.
pub fn normalize_title(title: &str) -> String {
    title.trim().to_lowercase()
}

/// Rewrites every `[[old]]` wikilink (any alias or heading suffix kept) to
/// name `new` instead. Returns `None` when nothing changed.
pub fn rename_wikilinks(markdown: &str, old_title: &str, new_title: &str) -> Option<String> {
    let old = normalize_title(old_title);
    let mut out = String::with_capacity(markdown.len());
    let mut cursor = 0;
    let mut changed = false;
    for link in parse_links(markdown) {
        let LinkTarget::Title(title) = &link.target else { continue };
        if normalize_title(title) != old {
            continue;
        }
        let inner = &markdown[link.start + 2..link.end - 2];
        // Keep whatever follows the title: `#Heading` and/or `|alias`.
        let rest_at = inner.find(['#', '|']).unwrap_or(inner.len());
        out.push_str(&markdown[cursor..link.start]);
        out.push_str("[[");
        out.push_str(new_title.trim());
        out.push_str(&inner[rest_at..]);
        out.push_str("]]");
        cursor = link.end;
        changed = true;
    }
    if !changed {
        return None;
    }
    out.push_str(&markdown[cursor..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(md: &str) -> Vec<String> {
        parse_links(md)
            .into_iter()
            .map(|l| match l.target {
                LinkTarget::Title(t) => format!("t:{t}"),
                LinkTarget::Id(id) => format!("id:{id}"),
            })
            .collect()
    }

    #[test]
    fn finds_wikilinks_and_page_links() {
        let md = "See [[Roadmap]] and [[Design Doc|the design]] plus [[Спека#Раздел]].\n\
                  Also [a page](page:abc123) but not [web](https://x.y). [Notes \\[old\\]](page:d4)";
        assert_eq!(titles(md), ["t:Roadmap", "t:Design Doc", "t:Спека", "id:abc123", "id:d4"]);
        let links = parse_links(md);
        assert_eq!(links[1].alias.as_deref(), Some("the design"));
        assert_eq!(&md[links[0].start..links[0].end], "[[Roadmap]]");
        assert_eq!(&md[links[3].start..links[3].end], "[a page](page:abc123)");
    }

    #[test]
    fn ignores_code() {
        let md = "`[[inline]]` and ``a ` [[two]]`` then [[real]]\n\
                  ```rust\n[[fenced]]\n```\n  ~~~\n[[tilde]]\n  ~~~\n[[after]]";
        assert_eq!(titles(md), ["t:real", "t:after"]);
    }

    #[test]
    fn finds_who_is_named() {
        let md = "# Plan\n- ask [@Ann \\] Lee](user:a1) and [@Боб](user:b2) [x](page:p)\n`[@No](user:c3)`\n[@](user:) [a](user:b c)";
        let found = mentions(md);
        assert_eq!(found.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["a1", "b2"]);
        assert_eq!(&md[found[1].1.clone()], "[@Боб](user:b2)");
        assert_eq!(mention_line(md, "b2"), Some("- ask [@Ann \\] Lee](user:a1) and [@Боб](user:b2) [x](page:p)"));
        assert_eq!(mention_line(md, "c3"), None);
        assert!(titles(md) == ["id:p"]);
        assert!(mentions("[@Ann](user:a").is_empty() && mentions("[a\\").is_empty());
    }

    #[test]
    fn rejects_malformed() {
        assert!(titles("[[]] [[ ]] [[a\nb]] [[x").is_empty());
        assert!(titles("[x](page:) [x](page:a b)").is_empty());
        assert_eq!(titles("\\[[escaped]] [[ok]]"), ["t:ok"]);
    }

    #[test]
    fn renames_keeping_alias_and_heading() {
        let md = "[[Old]] [[old|alias]] [[OLD#Part]] [[Older]] `[[Old]]`";
        assert_eq!(
            rename_wikilinks(md, "Old", "New Name").unwrap(),
            "[[New Name]] [[New Name|alias]] [[New Name#Part]] [[Older]] `[[Old]]`"
        );
        assert!(rename_wikilinks("[[Other]]", "Old", "New").is_none());
        // An embed is a link too, and stays an embed.
        assert_eq!(titles("![[Old#Part]]"), ["t:Old"]);
        assert_eq!(rename_wikilinks("![[Old#Part]]", "Old", "New").unwrap(), "![[New#Part]]");
    }
}
