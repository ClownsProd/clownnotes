//! To-dos in notes, gathered into one list.
//!
//! A task is a list item with a checkbox: `- [ ] Text`. It is for the people
//! it names (`[@Ann](user:ID)`), and due on the date it gives as
//! `due:2026-12-31` or, as Obsidian's Tasks plugin writes it, `📅 2026-12-31`.
//! The note is the only place a task lives; it is known by its line and text.
//!
//! Lines inside fenced code blocks are not tasks.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::doc::{Board, DocError, PageDoc};
use crate::links::mentions;
use crate::model::{Id, PageBrief, Viewer};

/// What a due date is written after.
pub const DUE: &str = "due:";

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    /// Its line in the markdown, counted from 0.
    pub line: u32,
    /// Its markdown after the checkbox, on that line.
    pub text: String,
    pub done: bool,
    pub people: Vec<Id>,
    /// A calendar date, `2026-12-31`.
    pub due: Option<String>,
}

/// A task of an organization, for the list of all of them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PageTask {
    pub page: PageBrief,
    /// The whiteboard card it is on; none when it is in the note.
    #[serde(default)]
    pub node_id: Option<Id>,
    pub line: u32,
    pub text: String,
    pub done: bool,
    #[serde(default)]
    pub people: Vec<Viewer>,
    #[serde(default)]
    pub due: Option<String>,
}

/// `POST /api/pages/{id}/tasks`: ticks a task or unticks it. The task is
/// looked for by its text when it is not at `line` any more.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TickTask {
    #[serde(default)]
    pub node_id: Option<Id>,
    pub line: u32,
    pub text: String,
    pub done: bool,
}

/// Which tasks to list.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TaskFilter {
    /// Those that are done too.
    #[serde(default)]
    pub done: bool,
    /// Only those of this person.
    #[serde(default)]
    pub person: Option<Id>,
    /// Only those due on this date or before it.
    #[serde(default)]
    pub due: Option<String>,
}

impl TaskFilter {
    pub fn allows(&self, done: bool, people: &[Id], due: Option<&str>) -> bool {
        (self.done || !done)
            && self.person.as_ref().is_none_or(|person| people.contains(person))
            && self.due.as_deref().is_none_or(|last| due.is_some_and(|due| due <= last))
    }
}

/// Puts tasks in the order they are listed: by date, those without one last,
/// then as they are on their pages.
pub fn sort(tasks: &mut [PageTask]) {
    tasks.sort_by(|a, b| {
        let key = |task: &PageTask| (task.due.is_none(), task.due.clone(), task.page.title.to_lowercase(), task.page.id.clone());
        key(a).cmp(&key(b)).then_with(|| (&a.node_id, a.line).cmp(&(&b.node_id, b.line)))
    });
}

/// Every task in `markdown`, in order.
pub fn parse_tasks(markdown: &str) -> Vec<Task> {
    // Most notes have none, and this is asked after every edit.
    if !markdown.contains("[ ]") && !markdown.contains("[x]") && !markdown.contains("[X]") {
        return Vec::new();
    }
    let mut tasks = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    for (number, line) in markdown.split('\n').enumerate() {
        let inner = line.trim_start_matches(' ');
        let mark = inner.bytes().next().filter(|c| matches!(c, b'`' | b'~'));
        let run = inner.bytes().take_while(|c| Some(*c) == mark).count();
        if let Some(mark) = mark.filter(|_| run >= 3 && line.len() - inner.len() <= 3) {
            match fence {
                None => fence = Some((mark, run)),
                Some((open, len)) if open == mark && run >= len && inner[run..].trim().is_empty() => fence = None,
                _ => {}
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        if let Some((at, done)) = checkbox(line) {
            let text = line[at + 3..].trim();
            tasks.push(Task {
                line: number as u32,
                text: text.to_owned(),
                done,
                people: distinct(mentions(text).into_iter().map(|(id, _)| id)),
                due: due_in(text).map(|(_, date)| date),
            });
        }
    }
    tasks
}

/// The tasks of a page: those of its note, then those of each card with the
/// card's id.
pub fn page_tasks(markdown: &str, board: &Board) -> Vec<(Option<Id>, Task)> {
    let on_cards = board
        .nodes
        .iter()
        .flat_map(|node| parse_tasks(&node.text).into_iter().map(|task| (Some(node.id.clone()), task)));
    parse_tasks(markdown).into_iter().map(|task| (None, task)).chain(on_cards).collect()
}

fn distinct(ids: impl Iterator<Item = Id>) -> Vec<Id> {
    let mut out: Vec<Id> = Vec::new();
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// Where the checkbox of a list item is on its line, and whether it is ticked.
fn checkbox(line: &str) -> Option<(usize, bool)> {
    let is_space = |c: char| c == ' ' || c == '\t';
    // Also in a quote.
    let item = line.trim_start_matches(|c| is_space(c) || c == '>');
    let after = match item.strip_prefix(['-', '*', '+']) {
        Some(after) => after,
        None => {
            let digits = item.bytes().take_while(u8::is_ascii_digit).count();
            item[digits..].strip_prefix(['.', ')']).filter(|_| (1..=9).contains(&digits))?
        }
    };
    let rest = after.trim_start_matches(is_space);
    if rest.len() == after.len() {
        return None;
    }
    let done = match rest.get(..3)? {
        "[ ]" => false,
        "[x]" | "[X]" => true,
        _ => return None,
    };
    let text = &rest[3..];
    (text.trim_end_matches('\r').is_empty() || text.starts_with(is_space)).then_some((line.len() - rest.len(), done))
}

/// Where `text` first gives a due date, and which.
pub fn due_in(text: &str) -> Option<(Range<usize>, String)> {
    due_dates(text).into_iter().next()
}

/// Every due date `text` gives and where, in order.
pub fn due_dates(text: &str) -> Vec<(Range<usize>, String)> {
    let mut found = Vec::new();
    for sign in [DUE, "📅"] {
        for (start, _) in text.match_indices(sign) {
            if sign == DUE && text[..start].chars().next_back().is_some_and(char::is_alphanumeric) {
                continue;
            }
            let after = &text[start + sign.len()..];
            let rest = if sign == DUE { after } else { after.trim_start_matches(['\u{fe0f}', ' ']) };
            let from = text.len() - rest.len();
            if let Some(date) = rest.get(..10).filter(|date| days_of(date).is_some())
                && !rest[10..].starts_with(|c: char| c.is_alphanumeric())
            {
                found.push((start..from + 10, date.to_owned()));
            }
        }
    }
    found.sort_by_key(|(range, _)| range.start);
    found
}

/// Days from 1970-01-01 to a date written `2026-12-31`; none when there is
/// no such date.
pub fn days_of(date: &str) -> Option<i64> {
    let bytes = date.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(at, c)| if at == 4 || at == 7 { *c == b'-' } else { c.is_ascii_digit() });
    if !shaped {
        return None;
    }
    let (year, month, day): (i64, i64, i64) = (date[..4].parse().ok()?, date[5..7].parse().ok()?, date[8..].parse().ok()?);
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let length = match month {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=length).contains(&day) {
        return None;
    }
    // Days from a civil date (Howard Hinnant's algorithm).
    let year = if month <= 2 { year - 1 } else { year };
    let (era, yoe) = (year.div_euclid(400), year.rem_euclid(400));
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    Some(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468)
}

/// The task on `line` when it still says `text`, or else the only one that
/// does; none when there is no telling which one is meant.
pub fn find(markdown: &str, line: u32, text: &str) -> Option<Task> {
    let mut tasks: Vec<Task> = parse_tasks(markdown).into_iter().filter(|task| task.text == text).collect();
    match tasks.iter().position(|task| task.line == line) {
        Some(at) => Some(tasks.swap_remove(at)),
        None if tasks.len() == 1 => tasks.pop(),
        None => None,
    }
}

/// `markdown` with a task, looked for as [`find`] does, ticked or not.
pub fn set_done(markdown: &str, line: u32, text: &str, done: bool) -> Option<String> {
    let task = find(markdown, line, text)?;
    let start: usize = markdown.split('\n').take(task.line as usize).map(|line| line.len() + 1).sum();
    let (at, was) = checkbox(markdown[start..].split('\n').next()?)?;
    let mut out = markdown.to_owned();
    if was != done {
        out.replace_range(start + at + 1..start + at + 2, if done { "x" } else { " " });
    }
    Some(out)
}

/// Ticks a task or unticks it in a page's document. Returns whether it was
/// found.
pub fn tick(doc: &PageDoc, task: &TickTask) -> Result<bool, DocError> {
    let change = |text: &str| set_done(text, task.line, &task.text, task.done);
    let Some(node_id) = &task.node_id else {
        let Some(text) = change(&doc.text()) else { return Ok(false) };
        doc.set_text(&text)?;
        return Ok(true);
    };
    let node = doc.board().nodes.into_iter().find(|node| node.id == *node_id);
    let Some((mut node, text)) = node.and_then(|node| change(&node.text).map(|text| (node, text))) else {
        return Ok(false);
    };
    node.text = text;
    doc.put_node(&node)?;
    Ok(true)
}

/// The task to show someone who was given one: the last open one for them,
/// as new ones are mostly written below the others.
pub fn last_for(markdown: &str, user_id: &str) -> Option<Task> {
    parse_tasks(markdown).into_iter().rfind(|task| !task.done && task.people.iter().any(|id| id == user_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(markdown: &str) -> Vec<(u32, bool, String)> {
        parse_tasks(markdown).into_iter().map(|task| (task.line, task.done, task.text)).collect()
    }

    #[test]
    fn tasks_are_list_items_with_a_checkbox() {
        let markdown = "- [ ] one\n    * [x] nested\n1. [X] numbered\r\n> - [ ] quoted\n\n- [ ]\n+ [ ] last";
        let expected = [
            (0, false, "one"),
            (1, true, "nested"),
            (2, true, "numbered"),
            (3, false, "quoted"),
            (5, false, ""),
            (6, false, "last"),
        ];
        assert_eq!(found(markdown), expected.map(|(line, done, text)| (line, done, text.to_owned())));
        for not in ["[ ] no", "-[ ] no", "- [ ]no", "- [y] no", "- [](x)", "text - [ ] no", "- [", "1234567890. [ ] no", "é [ ]"] {
            assert!(found(not).is_empty(), "{not}");
        }
        assert_eq!(found("```\n- [ ] code\n~~~\n```\n- [ ] yes\n~~~~\n~~~\n- [ ] no").len(), 1);
    }

    #[test]
    fn people_and_dates_are_read() {
        let task = &parse_tasks("- [ ] Ship [@Ann](user:a) [@Bob](user:b) [@Ann](user:a) due:2026-12-31, really")[0];
        assert_eq!(task.people, ["a", "b"]);
        assert_eq!(task.due.as_deref(), Some("2026-12-31"));
        let due = |text: &str| due_in(text).map(|(range, date)| (text[range].to_owned(), date));
        assert_eq!(due("Pay 📅 2024-02-29"), Some(("📅 2024-02-29".into(), "2024-02-29".into())));
        assert_eq!(due("(due:2026-01-02)"), Some(("due:2026-01-02".into(), "2026-01-02".into())));
        for not in ["due:2026-02-29", "due: 2026-01-01", "overdue:2026-01-01", "due:2026-13-01", "due:2026-01-011", "due:202é-01-01", "📅"] {
            assert_eq!(due(not), None, "{not}");
        }
    }

    #[test]
    fn dates_count_as_days() {
        for (date, days) in [("1970-01-01", 0), ("2000-02-29", 11_016), ("1969-12-31", -1), ("2001-09-09", 11_574)] {
            assert_eq!(days_of(date), Some(days));
        }
    }

    #[test]
    fn the_task_that_is_meant_is_ticked() {
        let markdown = "# T\n- [ ] same\n- [ ] é one\n- [ ] same";
        assert_eq!(set_done(markdown, 3, "same", true).unwrap(), "# T\n- [ ] same\n- [ ] é one\n- [x] same");
        // It moved, and there is only one like it.
        assert_eq!(set_done(markdown, 9, "é one", true).unwrap(), "# T\n- [ ] same\n- [x] é one\n- [ ] same");
        // Nobody can tell which one it was; or it is gone.
        assert_eq!(set_done(markdown, 2, "same", true), None);
        assert_eq!(set_done(markdown, 1, "other", true), None);
        // It already is.
        assert_eq!(set_done(markdown, 1, "same", false).unwrap(), markdown);
        assert_eq!(set_done("> 1) [X] q\r", 0, "q", false).unwrap(), "> 1) [ ] q\r");
    }

    #[test]
    fn the_last_open_one_is_shown() {
        let markdown = "- [ ] a [@A](user:a)\n- [ ] b [@A](user:a)\n- [x] c [@A](user:a)\n- [ ] d";
        assert_eq!(last_for(markdown, "a").unwrap().line, 1);
        assert_eq!(last_for(markdown, "b"), None);
    }
}
