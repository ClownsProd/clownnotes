//! Splitting a note into the blocks that are shown, and edited, one at a time.

use std::ops::Range;

/// The blocks of a markdown text: runs of lines separated by blank lines.
/// A fenced code block is one block whatever it contains. The ranges leave
/// out the blank lines between blocks and each block's final line break.
pub fn split(text: &str) -> Vec<Range<usize>> {
    let mut blocks = Vec::new();
    let mut start: Option<usize> = None;
    // The marker of the code fence that is open, if one is.
    let mut fence: Option<&str> = None;
    let (mut offset, mut end) = (0, 0);
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        let trimmed = content.trim_start();
        let is_fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
        if let Some(marker) = fence {
            if is_fence && trimmed.starts_with(marker) {
                fence = None;
            }
            end = offset + content.len();
        } else if trimmed.is_empty() {
            if let Some(start) = start.take() {
                blocks.push(start..end);
            }
        } else {
            start.get_or_insert(offset);
            if is_fence {
                fence = Some(&trimmed[..3]);
            }
            end = offset + content.len();
        }
        offset += line.len();
    }
    if let Some(start) = start {
        blocks.push(start..end);
    }
    blocks
}

/// Whether a block is better edited in a fixed-width font: code and tables
/// are laid out in columns.
pub fn is_columnar(block: &str) -> bool {
    let start = block.trim_start();
    start.starts_with("```") || start.starts_with("~~~") || start.starts_with('|')
}

/// What Enter does at the end of `line` when it is a list item: the marker
/// that starts the next item, and whether the line holds nothing but its own
/// marker (so Enter ends the list instead).
pub fn next_list_marker(line: &str) -> Option<(String, bool)> {
    let indent_len = line.len() - line.trim_start().len();
    let (indent, rest) = line.split_at(indent_len);
    let (bullet, after) = if let Some(after) = ["- ", "* ", "+ "].iter().find_map(|b| rest.strip_prefix(b)) {
        (rest[..2].to_owned(), after)
    } else {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let after = rest[digits..].strip_prefix(". ")?;
        let number: u64 = rest[..digits].parse().ok()?;
        (format!("{}. ", number + 1), after)
    };
    // A task keeps being a task, unticked.
    let (task, content) = match ["[ ] ", "[x] ", "[X] "].iter().find_map(|t| after.strip_prefix(t)) {
        Some(content) => ("[ ] ", content),
        None if matches!(after, "[ ]" | "[x]" | "[X]") => ("[ ] ", ""),
        None => ("", after),
    };
    Some((format!("{indent}{bullet}{task}"), content.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::{is_columnar, next_list_marker, split};

    #[test]
    fn enter_continues_a_list() {
        let next = |line: &str| next_list_marker(line);
        assert_eq!(next("- milk"), Some(("- ".into(), false)));
        assert_eq!(next("  * nested"), Some(("  * ".into(), false)));
        assert_eq!(next("3. third"), Some(("4. ".into(), false)));
        assert_eq!(next("- [x] done"), Some(("- [ ] ".into(), false)));
        // Only the marker: Enter ends the list.
        assert_eq!(next("- "), Some(("- ".into(), true)));
        assert_eq!(next("- [ ] "), Some(("- [ ] ".into(), true)));
        assert_eq!(next("2. "), Some(("3. ".into(), true)));
        assert_eq!(next("plain text"), None);
        assert_eq!(next("-not a list"), None);
        assert_eq!(next("1.5 is a number"), None);
        assert!(is_columnar("```rust\nfn a() {}\n```") && is_columnar("| a | b |") && !is_columnar("# Title"));
    }

    fn blocks(text: &str) -> Vec<&str> {
        split(text).into_iter().map(|range| &text[range]).collect()
    }

    #[test]
    fn blank_lines_separate_blocks() {
        assert_eq!(blocks("# Title\n\nFirst\nstill first\n\n\n- a\n- b\n"), ["# Title", "First\nstill first", "- a\n- b"]);
        assert_eq!(blocks(""), Vec::<&str>::new());
        assert_eq!(blocks("\n\n  \n"), Vec::<&str>::new());
        assert_eq!(blocks("one"), ["one"]);
        assert_eq!(blocks("Привет\r\n\r\nмир\r\n"), ["Привет", "мир"]);
    }

    #[test]
    fn a_code_fence_stays_whole() {
        let text = "before\n\n```rust\nfn a() {}\n\nfn b() {}\n```\n\nafter";
        assert_eq!(blocks(text), ["before", "```rust\nfn a() {}\n\nfn b() {}\n```", "after"]);
        // An unclosed fence runs to the end.
        assert_eq!(blocks("```\na\n\nb"), ["```\na\n\nb"]);
    }
}
