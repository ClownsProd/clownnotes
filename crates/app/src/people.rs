//! The people of the open organization, who can be named with `@`, and the
//! names they go by now.

use clown_core::Viewer;
use gpui_kit::{App, Global};

#[derive(Default)]
struct People(Vec<Viewer>);

impl Global for People {}

/// Everyone who can be named here; nobody in local notes and public links.
pub fn all(cx: &App) -> &[Viewer] {
    cx.try_global::<People>().map(|people| people.0.as_slice()).unwrap_or_default()
}

/// The name someone goes by now, which may not be the one in a mention.
pub fn name<'a>(id: &str, cx: &'a App) -> Option<&'a str> {
    all(cx).iter().find(|person| person.id == id).map(|person| person.name.as_str())
}

pub fn set(people: Vec<Viewer>, cx: &mut App) {
    if all(cx) != people {
        cx.set_global(People(people));
        cx.refresh_windows();
    }
}

/// The people `query`, typed after an `@`, may mean: each of its words
/// begins a word of the name.
pub fn matching(people: &[Viewer], query: &str) -> Vec<Viewer> {
    let query = query.to_lowercase();
    let named = |person: &&Viewer| {
        let name = person.name.to_lowercase();
        query.split_whitespace().all(|word| name.split_whitespace().any(|part| part.starts_with(word)))
    };
    people.iter().filter(named).cloned().collect()
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports its own `test` attribute, which would shadow the standard one.
    use super::matching;
    use clown_core::Viewer;

    #[test]
    fn people_are_found_by_the_words_of_their_names() {
        let people: Vec<Viewer> =
            ["Ann Lee", "Bob", "Анна Ли"].iter().map(|name| Viewer { id: (*name).into(), name: (*name).into() }).collect();
        let found = |query: &str| matching(&people, query).into_iter().map(|p| p.name).collect::<Vec<_>>();
        assert_eq!(found("").len(), 3);
        assert_eq!(found("l"), ["Ann Lee"]);
        assert_eq!(found("lee an"), ["Ann Lee"]);
        assert_eq!(found("ан"), ["Анна Ли"]);
        assert!(found("nn").is_empty());
    }
}
