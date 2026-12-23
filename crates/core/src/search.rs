//! Finding pages by the words typed: one set of rules for the server, for
//! local notes and for what the client marks in the results.
//!
//! A page matches when every word is somewhere in its title, its note or a
//! card on its whiteboard, in any order. A part in quotes has to be there as
//! it is written. Case does not matter, in any script.

use std::cmp::Reverse;
use std::ops::Range;

use crate::model::{Id, PageBrief, SearchHit};

/// What to look for, read from the text typed.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    /// The words and quoted parts, lowercase, each once.
    terms: Vec<String>,
    /// All of it as one piece: pages holding this come first.
    phrase: String,
}

impl Query {
    /// `None` when there is nothing to look for.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts: Vec<String> = Vec::new();
        // Every second piece is in quotes. One still being typed has no
        // closing quote yet and runs to the end.
        for (ix, piece) in text.to_lowercase().split(['"', '“', '”', '„', '«', '»']).enumerate() {
            let words = piece.split_whitespace().map(str::to_owned);
            if ix % 2 == 0 {
                parts.extend(words);
            } else {
                parts.push(words.collect::<Vec<_>>().join(" "));
            }
        }
        parts.retain(|part| !part.is_empty());
        let phrase = parts.join(" ");
        let mut terms: Vec<String> = Vec::new();
        for part in parts {
            if !terms.contains(&part) {
                terms.push(part);
            }
        }
        (!terms.is_empty()).then_some(Self { terms, phrase })
    }

    /// Whether every word is in `text`.
    pub fn matches(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.terms.iter().all(|term| text.contains(term))
    }

    /// How well a page matches, or `None` when a word is missing.
    fn rank(&self, page: &Candidate) -> Option<Rank> {
        let title = page.title.trim().to_lowercase();
        if title == self.phrase {
            return Some(Rank::Title);
        }
        if title.contains(&self.phrase) {
            return Some(Rank::PhraseInTitle);
        }
        let missing: Vec<&String> = self.terms.iter().filter(|term| !title.contains(*term)).collect();
        if missing.is_empty() {
            return Some(Rank::WordsInTitle);
        }
        let (text, cards) = (page.text.to_lowercase(), page.cards.to_lowercase());
        if text.contains(&self.phrase) || cards.contains(&self.phrase) {
            return Some(Rank::PhraseInText);
        }
        missing.iter().all(|term| text.contains(*term) || cards.contains(*term)).then_some(Rank::Words)
    }

    /// The parts of `text` to mark as found: byte ranges, in order and apart.
    pub fn marks(&self, text: &str) -> Vec<Range<usize>> {
        let folded = Folded::new(text);
        let mut found: Vec<Range<usize>> = self
            .terms
            .iter()
            .flat_map(|term| {
                let term = fold(term);
                folded.find_all(&term).into_iter().map(move |at| at..at + term.len())
            })
            .map(|chars| folded.bytes(chars))
            .collect();
        found.sort_by_key(|range| (range.start, range.end));
        let mut marks: Vec<Range<usize>> = Vec::new();
        for range in found {
            match marks.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => marks.push(range),
            }
        }
        marks
    }

    /// Where in `text` most of the words are, and how many of them are there.
    fn best(&self, folded: &Folded) -> Best {
        // Where each word begins; the whole phrase counts as one more.
        let places: Vec<(usize, Vec<usize>)> = self
            .terms
            .iter()
            .chain((self.terms.len() > 1).then_some(&self.phrase))
            .map(|term| {
                let term = fold(term);
                (term.len(), folded.find_all(&term))
            })
            .collect();
        let mut starts: Vec<usize> =
            places.iter().flat_map(|(_, at)| at).map(|at| at.saturating_sub(EXCERPT_BEFORE)).collect();
        starts.sort_unstable();
        starts.dedup();
        let shown = |start: usize| {
            places
                .iter()
                .filter(|(len, at)| {
                    at.get(at.partition_point(|at| *at < start)).is_some_and(|at| at + len <= start + EXCERPT_LENGTH)
                })
                .count()
        };
        // The earliest of the best.
        let (count, start) =
            starts.into_iter().map(|start| (shown(start), start)).max_by_key(|(n, start)| (*n, Reverse(*start))).unwrap_or((0, 0));
        let first = places.iter().filter_map(|(_, at)| at.get(at.partition_point(|at| *at < start))).min().copied();
        Best { count, start, first }
    }

    /// The place to show of a page found by what it says: the byte where the
    /// words of its excerpt begin, and how many of them are there.
    pub fn place(&self, text: &str) -> Option<(usize, usize)> {
        let folded = Folded::new(text);
        let best = self.best(&folded);
        best.first.map(|at| (best.count, folded.offsets[at]))
    }

    /// A short excerpt of `text` where most of the words are, and how many of
    /// them it shows. Without any, the start of the text.
    fn excerpt(&self, text: &str) -> (usize, String) {
        let folded = Folded::new(text);
        let Best { count, start, .. } = self.best(&folded);
        let len = folded.chars.len();
        let end = (start + EXCERPT_LENGTH).min(len);
        let mut out = text[folded.bytes(start..end)].split_whitespace().collect::<Vec<_>>().join(" ");
        if start > 0 {
            out.insert(0, '…');
        }
        if end < len {
            out.push('…');
        }
        (count, out)
    }

    /// The excerpt to show for a page: from its note, or from its whiteboard
    /// when more of the words are there.
    fn snippet(&self, text: &str, cards: &str) -> String {
        let (in_text, text) = self.excerpt(text);
        if cards.is_empty() {
            return text;
        }
        let (in_cards, cards) = self.excerpt(cards);
        if in_cards > in_text { cards } else { text }
    }
}

/// How much an excerpt shows before the words, in characters.
const EXCERPT_BEFORE: usize = 40;
const EXCERPT_LENGTH: usize = 160;

/// The part of a text to show, in characters.
struct Best {
    /// How many of the words are in it.
    count: usize,
    start: usize,
    /// The first of the words in it.
    first: Option<usize>,
}

/// How well a page matches, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// The title is what was typed.
    Title,
    PhraseInTitle,
    WordsInTitle,
    PhraseInText,
    Words,
}

/// A page to look at.
#[derive(Clone, Copy)]
pub struct Candidate<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub updated_at: i64,
    /// The note.
    pub text: &'a str,
    /// The text of the whiteboard's cards, a line or more for each.
    pub cards: &'a str,
}

struct Found {
    rank: Rank,
    updated_at: i64,
    id: Id,
    title: String,
    text: String,
    cards: String,
}

/// A search in progress: offered every page, it keeps the best.
pub struct Search {
    query: Query,
    limit: usize,
    found: Vec<Found>,
}

impl Search {
    pub fn new(query: Query, limit: usize) -> Self {
        Self { query, limit, found: Vec::new() }
    }

    pub fn offer(&mut self, page: Candidate) {
        let Some(rank) = self.query.rank(&page) else { return };
        self.found.push(Found {
            rank,
            updated_at: page.updated_at,
            id: page.id.to_owned(),
            title: page.title.to_owned(),
            text: page.text.to_owned(),
            cards: page.cards.to_owned(),
        });
        // Now and then, drop what cannot be among the best any more.
        if self.found.len() >= 2 * self.limit.max(32) {
            self.keep_best();
        }
    }

    fn keep_best(&mut self) {
        self.found.sort_by(|a, b| a.rank.cmp(&b.rank).then(b.updated_at.cmp(&a.updated_at)));
        self.found.truncate(self.limit);
    }

    /// The best matches, best first; among equals the last changed.
    pub fn finish(mut self) -> Vec<SearchHit> {
        self.keep_best();
        let Self { query, found, .. } = self;
        found
            .into_iter()
            .map(|found| SearchHit {
                snippet: query.snippet(&found.text, &found.cards),
                page: PageBrief { id: found.id, title: found.title },
            })
            .collect()
    }
}

/// Lowercase with one character for one, so that places stay comparable.
fn fold(text: &str) -> Vec<char> {
    text.chars().map(fold_char).collect()
}

fn fold_char(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// A text folded for looking things up in it, with where each character was.
struct Folded {
    chars: Vec<char>,
    /// The byte where each character begins, and the length at the end.
    offsets: Vec<usize>,
}

impl Folded {
    fn new(text: &str) -> Self {
        let mut offsets: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
        offsets.push(text.len());
        Self { chars: fold(text), offsets }
    }

    fn find_all(&self, term: &[char]) -> Vec<usize> {
        if term.is_empty() {
            return Vec::new();
        }
        self.chars.windows(term.len()).enumerate().filter(|(_, w)| *w == term).map(|(at, _)| at).collect()
    }

    fn bytes(&self, chars: Range<usize>) -> Range<usize> {
        self.offsets[chars.start]..self.offsets[chars.end]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page<'a>(id: &'a str, title: &'a str, updated_at: i64, text: &'a str, cards: &'a str) -> Candidate<'a> {
        Candidate { id, title, updated_at, text, cards }
    }

    fn search(query: &str, pages: &[Candidate]) -> Vec<String> {
        let mut search = Search::new(Query::parse(query).unwrap(), 10);
        pages.iter().for_each(|page| search.offer(*page));
        search.finish().into_iter().map(|hit| hit.page.id).collect()
    }

    #[test]
    fn words_match_in_any_order_and_place() {
        let pages = [
            page("a", "Plan for the release", 1, "", ""),
            page("b", "Release", 2, "Here is the plan.", ""),
            page("c", "Board", 3, "", "release\nplan B"),
            page("d", "Release", 4, "Nothing planned... no, a pla n.", ""),
            page("e", "Release notes", 5, "Nothing.", ""),
        ];
        assert_eq!(search("release plan", &pages), ["a", "d", "c", "b"]);
        assert_eq!(search("PLAN  release", &pages), ["a", "d", "c", "b"]);
        assert!(search("release plan budget", &pages).is_empty());
    }

    #[test]
    fn quoted_parts_match_as_they_are() {
        let pages = [page("a", "One", 1, "the release plan", ""), page("b", "Two", 2, "plan the release", "")];
        assert_eq!(search("\"release plan\"", &pages), ["a"]);
        assert_eq!(search("the “release plan”", &pages), ["a"]);
        // The closing quote is not typed yet.
        assert_eq!(search("\"plan the", &pages), ["b"]);
        assert_eq!(Query::parse(" \"\" "), None);
        assert_eq!(Query::parse("  "), None);
    }

    #[test]
    fn titles_come_first_then_the_whole_phrase_then_the_last_changed() {
        let pages = [
            page("words", "Other", 9, "plan of a release", ""),
            page("newer phrase", "Other", 8, "our release plan", ""),
            page("phrase", "Other", 7, "a release plan", ""),
            page("title words", "Plan: release", 3, "", ""),
            page("in title", "The release plan", 2, "", ""),
            page("title", "Release plan", 1, "", ""),
        ];
        let order = ["title", "in title", "title words", "newer phrase", "phrase", "words"];
        assert_eq!(search("release plan", &pages), order);
    }

    #[test]
    fn many_matches_keep_the_best() {
        let ids: Vec<String> = (0..500).map(|n| n.to_string()).collect();
        let pages: Vec<Candidate> =
            ids.iter().enumerate().map(|(n, id)| page(id, if n == 3 { "x" } else { "y" }, n as i64, "x", "")).collect();
        let hits = search("x", &pages);
        assert_eq!(hits.len(), 10);
        assert_eq!(hits[..3], ["3", "499", "498"]);
    }

    #[test]
    fn marks_and_excerpts_show_the_words() {
        let query = Query::parse("ДОСКА план").unwrap();
        let text = "План: Доска и доска";
        let marked: Vec<&str> = query.marks(text).into_iter().map(|range| &text[range]).collect();
        assert_eq!(marked, ["План", "Доска", "доска"]);
        // Overlapping and touching matches become one.
        assert_eq!(Query::parse("abc cd ef").unwrap().marks("xabcdefx"), [1..7]);

        // The excerpt is taken where both words are, not at the first of them.
        let long = format!("план {} доска, план {}", "слово ".repeat(60), "слово ".repeat(60));
        let (shown, excerpt) = query.excerpt(&long);
        assert_eq!(shown, 2);
        assert!(excerpt.contains("доска, план") && excerpt.starts_with('…') && excerpt.ends_with('…'), "{excerpt}");
        let (count, at) = query.place(&long).unwrap();
        assert!(count == 2 && long[at..].starts_with("доска, план"));
        assert_eq!(query.place("nothing"), None);
        // Nothing found: the start of the text.
        assert_eq!(query.excerpt(&"x".repeat(300)).1.chars().count(), 161);
        assert_eq!(query.excerpt("").1, "");
        // From a card when the words are there.
        assert_eq!(query.snippet("Text", "план\nдоска"), "план доска");
    }
}
