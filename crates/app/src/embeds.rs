//! Pages shown inside other pages, `![[Page]]`: which page an embed means, and
//! the notes of those pages, fetched once and again when they change.

use std::collections::HashMap;
use std::rc::Rc;

use clown_core::doc::PageDoc;
use clown_core::links::{PAGE_SCHEME, normalize_title};
use clown_core::{Id, PageDetail, PageMeta, SharedPage, proto};
use gpui_kit::*;

use crate::net::{Api, NetResult};
use crate::rich::model::{self, Block, Kind};

/// The note of an embedded page, as far as it has loaded.
#[derive(Clone)]
pub enum Shown {
    Loading,
    Ready(Rc<Vec<Block>>),
    Failed,
}

struct Note {
    shown: Shown,
    /// The page has changed since this was asked for.
    stale: bool,
    fetching: bool,
}

#[derive(Default)]
struct Embeds {
    api: Option<Api>,
    /// The public link pages are read through, when there is no account.
    share: Option<String>,
    /// The pages that can be shown; None until they are known.
    pages: Option<Vec<PageMeta>>,
    notes: HashMap<Id, Note>,
    /// Counts the sources, so that an answer for an earlier one is dropped.
    source: u64,
}

impl Global for Embeds {}

/// Sets who fetches pages: a signed-in session, or a public link.
pub fn set_source(api: Api, share: Option<String>, cx: &mut App) {
    let source = cx.default_global::<Embeds>().source + 1;
    cx.set_global(Embeds { api: Some(api), share, source, ..Default::default() });
}

/// Forgets the account being left, so that its local notes can close.
pub fn clear_source(cx: &mut App) {
    let source = cx.default_global::<Embeds>().source + 1;
    cx.set_global(Embeds { source, ..Default::default() });
}

/// The pages there are: an embed of any other shows that it is missing.
pub fn set_pages(pages: Vec<PageMeta>, cx: &mut App) {
    cx.default_global::<Embeds>().pages = Some(pages);
    cx.refresh_windows();
}

/// A page changed: it is fetched again where it is shown.
pub fn changed(page: &str, cx: &mut App) {
    if let Some(note) = cx.default_global::<Embeds>().notes.get_mut(page) {
        note.stale = true;
        cx.refresh_windows();
    }
}

/// Any page may have changed, as after a time without a connection.
pub fn all_changed(cx: &mut App) {
    for note in cx.default_global::<Embeds>().notes.values_mut() {
        note.stale = true;
    }
    cx.refresh_windows();
}

/// What an embed points at.
pub enum Target {
    Page(PageMeta),
    /// No such page, or not one that this reader can open.
    Missing,
    /// The pages are not known yet.
    Unknown,
}

pub fn target(url: &str, cx: &App) -> Target {
    match cx.try_global::<Embeds>().and_then(|embeds| embeds.pages.as_ref()) {
        Some(pages) => resolve(url, pages).cloned().map_or(Target::Missing, Target::Page),
        None => Target::Unknown,
    }
}

/// The page that `wiki:Title#Section` or `page:ID` means.
fn resolve<'a>(url: &str, pages: &'a [PageMeta]) -> Option<&'a PageMeta> {
    if let Some(id) = url.strip_prefix(PAGE_SCHEME) {
        return pages.iter().find(|page| page.id == id);
    }
    let title = normalize_title(url.strip_prefix("wiki:")?.split('#').next()?);
    pages.iter().find(|page| normalize_title(&page.title) == title)
}

/// The section an embed is limited to: of `Page#Part#Detail`, the last.
pub fn section_of(url: &str) -> Option<&str> {
    let (_, section) = url.strip_prefix("wiki:")?.rsplit_once('#')?;
    Some(section.trim()).filter(|section| !section.is_empty())
}

/// The part of a note under the heading `name`, up to the next heading of
/// its level or above.
pub fn section<'a>(blocks: &'a [Block], name: &str) -> Option<&'a [Block]> {
    // Obsidian leaves some punctuation out of such links.
    let plain = |text: &str| text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    let wanted = plain(name);
    let level_of = |block: &Block| match block.kind {
        Kind::Heading(level) => Some(level),
        _ => None,
    };
    let start = blocks.iter().position(|block| level_of(block).is_some() && plain(&block.text.text) == wanted)?;
    let level = level_of(&blocks[start])?;
    let rest = &blocks[start + 1..];
    let len = rest.iter().position(|block| level_of(block).is_some_and(|other| other <= level)).unwrap_or(rest.len());
    Some(&blocks[start..start + 1 + len])
}

/// The note of a page. Starts fetching it the first time, and again after it
/// changed; until the new one is here, the old one is shown.
pub fn note(id: &str, cx: &mut App) -> Shown {
    let embeds = cx.default_global::<Embeds>();
    let Some(api) = embeds.api.clone() else { return Shown::Failed };
    let note = embeds.notes.entry(id.to_owned()).or_insert(Note { shown: Shown::Loading, stale: true, fetching: false });
    let shown = note.shown.clone();
    if !note.stale || note.fetching {
        return shown;
    }
    note.stale = false;
    note.fetching = true;
    let (share, source, id) = (embeds.share.clone(), embeds.source, id.to_owned());
    cx.spawn(async move |cx| {
        let shown = match fetch(&api, share.as_deref(), &id).await {
            Ok(text) => Shown::Ready(Rc::new(model::parse(&text))),
            Err(error) => {
                log::warn!("could not load the embedded page {id}: {error}");
                Shown::Failed
            }
        };
        let _ = cx.update(|cx| {
            let embeds = cx.default_global::<Embeds>();
            if embeds.source == source
                && let Some(note) = embeds.notes.get_mut(&id)
            {
                note.shown = shown;
                note.fetching = false;
                cx.refresh_windows();
            }
        });
    })
    .detach();
    shown
}

async fn fetch(api: &Api, share: Option<&str>, id: &str) -> NetResult<String> {
    let Some(token) = share else {
        return Ok(api.get::<PageDetail>(&format!("/api/pages/{id}")).await?.markdown);
    };
    let page = api.get::<SharedPage>(&format!("/api/public/{token}/pages/{id}")).await?;
    let doc = proto::b64_decode(&page.snapshot).and_then(|bytes| PageDoc::from_bytes(&bytes).ok());
    Ok(doc.map(|doc| doc.text()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::{resolve, section, section_of};
    use crate::rich::model::{parse, serialize};
    use clown_core::PageMeta;

    #[test]
    fn embeds_find_their_page_and_section() {
        let page = |id: &str, title: &str| PageMeta {
            id: id.into(),
            org_id: "o".into(),
            parent_id: None,
            position: 0.,
            title: title.into(),
            icon: None,
            whiteboard: false,
            created_at: 0,
            updated_at: 0,
        };
        let pages = [page("a", "Plan"), page("b", "Release notes")];
        let id = |url: &str| resolve(url, &pages).map(|page| page.id.as_str());
        assert_eq!(id("wiki:plan#Goals"), Some("a"));
        assert_eq!(id("wiki:Release notes"), Some("b"));
        assert_eq!(id("page:b"), Some("b"));
        assert_eq!(id("page:zz"), None);
        assert_eq!(id("wiki:Other"), None);
        assert_eq!(section_of("wiki:Plan#Goals#This year"), Some("This year"));
        assert_eq!(section_of("wiki:Plan"), None);

        let blocks = parse("Intro\n\n## Goals: *all*\n\nShip.\n\n### Later\n\nRest.\n\n## Risks\n\nNone.");
        let shown = |name: &str| section(&blocks, name).map(serialize);
        assert_eq!(shown("goals all").as_deref(), Some("## Goals: *all*\n\nShip.\n\n### Later\n\nRest."));
        assert_eq!(shown("Later").as_deref(), Some("### Later\n\nRest."));
        assert_eq!(shown("Risks").as_deref(), Some("## Risks\n\nNone."));
        assert_eq!(shown("Intro"), None);
    }
}
