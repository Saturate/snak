use std::ops::Range;

/// A run of text the composer keeps whole, such as a mention. Deleting into it
/// removes all of it, typing inside it turns it back into plain text, and
/// Markdown is not parsed inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// Byte range of the token's text in the source.
    pub range: Range<usize>,
    /// What the caller attached to the token, such as a person's id.
    pub key: String,
}

/// The composer's source together with the tokens in it, for saving and
/// restoring what was typed without losing the tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub text: String,
    /// Sorted by position and never overlapping.
    pub tokens: Vec<Token>,
}

impl Draft {
    /// Plain text without tokens.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tokens: Vec::new(),
        }
    }

    /// Whether there is nothing but whitespace.
    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// The draft without leading and trailing whitespace.
    pub fn trimmed(&self) -> Self {
        let start = self.text.len() - self.text.trim_start().len();
        let end = start + self.text.trim().len();
        Self {
            text: self.text[start..end].to_string(),
            tokens: self
                .tokens
                .iter()
                .filter(|t| t.range.start >= start && t.range.end <= end)
                .map(|t| Token {
                    range: t.range.start - start..t.range.end - start,
                    key: t.key.clone(),
                })
                .collect(),
        }
    }

    /// This draft, then `separator`, then `next`.
    pub fn joined(mut self, separator: &str, next: Draft) -> Self {
        let offset = self.text.len() + separator.len();
        self.text.push_str(separator);
        self.text.push_str(&next.text);
        self.tokens.extend(next.tokens.into_iter().map(|t| Token {
            range: t.range.start + offset..t.range.end + offset,
            key: t.key,
        }));
        self
    }

    /// The text `token` covers, or `None` when its range isn't in the text.
    pub fn token_text(&self, token: &Token) -> Option<&str> {
        self.text.get(token.range.clone())
    }
}

/// The tokens that can be trusted in `text`: in order, inside it, on character
/// boundaries, non-empty, on one line and not overlapping.
pub(crate) fn valid<'a>(text: &str, tokens: &'a [Token]) -> Vec<(usize, &'a Token)> {
    let mut sorted: Vec<(usize, &Token)> = tokens.iter().enumerate().collect();
    sorted.sort_by_key(|(_, t)| t.range.start);
    let mut out: Vec<(usize, &Token)> = Vec::with_capacity(sorted.len());
    for (index, token) in sorted {
        let range = &token.range;
        let fits = range.start < range.end
            && text
                .get(range.clone())
                .is_some_and(|inner| !inner.contains(['\n', '\r']));
        let after_previous = out
            .last()
            .is_none_or(|(_, last)| last.range.end <= range.start);
        if fits && after_previous {
            out.push((index, token));
        }
    }
    out
}

/// One change to the text: `old[start..old_end]` became `new[start..new_end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Edit {
    pub start: usize,
    pub old_end: usize,
    pub new_end: usize,
}

/// The single edit that turns `old` into `new`, placed so the caret sits at or
/// after its end. Without the caret, deleting one of two equal characters
/// can't tell which one went.
pub(crate) fn edit_between(old: &str, new: &str, cursor: usize) -> Option<Edit> {
    if old == new {
        return None;
    }
    let cursor = floor_boundary(new, cursor.min(new.len()));
    let shorter = old.len().min(new.len());
    let common_suffix = old
        .bytes()
        .rev()
        .zip(new.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mut suffix = common_suffix.min(new.len() - cursor).min(shorter);
    while !new.is_char_boundary(new.len() - suffix) || !old.is_char_boundary(old.len() - suffix) {
        suffix -= 1;
    }
    let common_prefix = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let start = floor_boundary(new, common_prefix.min(shorter - suffix));
    Some(Edit {
        start,
        old_end: old.len() - suffix,
        new_end: new.len() - suffix,
    })
}

/// The edit that turns `old` into `new` when the caret says nothing about
/// where it happened, as after undo, redo or indenting a line. Of the placements that fit, the
/// first that doesn't cut into one of `tokens` wins.
pub(crate) fn history_edit_between(old: &str, new: &str, tokens: &[Token]) -> Option<Edit> {
    if old == new {
        return None;
    }
    let shorter = old.len().min(new.len());
    let prefix = floor_boundary(
        new,
        old.bytes()
            .zip(new.bytes())
            .take_while(|(a, b)| a == b)
            .count()
            .min(shorter),
    );
    let mut suffix = old
        .bytes()
        .rev()
        .zip(new.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count()
        .min(shorter);
    while !new.is_char_boundary(new.len() - suffix) || !old.is_char_boundary(old.len() - suffix) {
        suffix -= 1;
    }
    let placed = |start: usize, suffix: usize| Edit {
        start,
        old_end: old.len() - suffix,
        new_end: new.len() - suffix,
    };
    let after_prefix = placed(prefix, suffix.min(shorter - prefix));
    let before_suffix = placed(floor_boundary(new, prefix.min(shorter - suffix)), suffix);
    [after_prefix, before_suffix]
        .into_iter()
        .find(|edit| !tokens.iter().any(|t| cuts(edit, &t.range)))
        .or(Some(after_prefix))
}

/// `tokens` moved for an indent or outdent: when `old` and `new` have the
/// same lines and each line changed only in its leading spaces and tabs, every
/// token moves with its own line. `None` for any other change. A token inside
/// a line's old indent is dropped.
pub(crate) fn reindented(old: &str, new: &str, tokens: &[Token]) -> Option<Vec<Token>> {
    let indent = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let mut lines = Vec::new();
    let (mut old_start, mut new_start) = (0, 0);
    let mut new_lines = new.split('\n');
    for old_line in old.split('\n') {
        let new_line = new_lines.next()?;
        if old_line[indent(old_line)..] != new_line[indent(new_line)..] {
            return None;
        }
        lines.push((
            old_start,
            indent(old_line),
            new_start,
            indent(new_line),
            old_line.len(),
        ));
        old_start += old_line.len() + 1;
        new_start += new_line.len() + 1;
    }
    if new_lines.next().is_some() {
        return None;
    }
    Some(
        tokens
            .iter()
            .filter_map(|token| {
                let &(old_line, old_indent, new_line, new_indent, _) = lines
                    .iter()
                    .find(|(start, _, _, _, len)| token.range.start <= start + len)?;
                let into_text = token.range.start.checked_sub(old_line + old_indent)?;
                let start = new_line + new_indent + into_text;
                Some(Token {
                    range: start..start + token.range.len(),
                    key: token.key.clone(),
                })
            })
            .collect(),
    )
}

fn cuts(edit: &Edit, token: &Range<usize>) -> bool {
    if edit.start == edit.old_end {
        token.start < edit.start && edit.start < token.end
    } else {
        edit.start < token.end && edit.old_end > token.start
    }
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// What a change that touches a token does to the rest of its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Touch {
    /// A deletion the user made: what's left of the token goes too.
    DeleteRest,
    /// Undo, redo, a replacement or a program's edit: the text stays as it is.
    KeepText,
}

/// Moves `tokens` past `edit`. A token the edit cuts into is dropped. With
/// [`Touch::DeleteRest`] and an edit that only deletes, the ranges of what's
/// left of the token in the new text are returned, last first, for deleting.
pub(crate) fn apply(tokens: &mut Vec<Token>, edit: Edit, touch: Touch) -> Vec<Range<usize>> {
    let delete_rest = touch == Touch::DeleteRest && edit.new_end == edit.start;
    let shift = |at: usize| at + edit.new_end - edit.old_end;
    let mut leftovers = Vec::new();
    tokens.retain_mut(|token| {
        let Range { start, end } = token.range;
        if edit.old_end <= start {
            token.range = shift(start)..shift(end);
            return true;
        }
        if edit.start >= end {
            return true;
        }
        if !delete_rest {
            return false;
        }
        if start < edit.start {
            leftovers.push(start..edit.start);
        }
        if edit.old_end < end {
            leftovers.push(edit.new_end..shift(end));
        }
        false
    });
    leftovers.sort_by_key(|range| std::cmp::Reverse(range.start));
    leftovers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(range: Range<usize>) -> Token {
        Token {
            range,
            key: "k".into(),
        }
    }

    fn edit(start: usize, old_end: usize, new_end: usize) -> Edit {
        Edit {
            start,
            old_end,
            new_end,
        }
    }

    #[test]
    fn typing_finds_the_edit_at_the_caret() {
        assert_eq!(edit_between("ab", "axb", 2), Some(edit(1, 1, 2)));
        assert_eq!(edit_between("aa", "aaa", 2), Some(edit(1, 1, 2)));
        assert_eq!(edit_between("same", "same", 2), None);
    }

    #[test]
    fn deleting_one_of_two_equal_characters_uses_the_caret() {
        assert_eq!(edit_between("@Annn", "@Ann", 3), Some(edit(3, 4, 3)));
        assert_eq!(edit_between("@Annn", "@Ann", 4), Some(edit(4, 5, 4)));
    }

    #[test]
    fn edits_land_on_character_boundaries() {
        let found = edit_between("aæb", "aøb", 3).expect("an edit");
        assert_eq!(found, edit(1, 3, 3));
    }

    #[test]
    fn edits_before_a_token_move_it() {
        let mut tokens = vec![token(4..9)];
        assert!(apply(&mut tokens, edit(0, 0, 2), Touch::DeleteRest).is_empty());
        assert_eq!(tokens[0].range, 6..11);
        assert!(apply(&mut tokens, edit(0, 3, 0), Touch::DeleteRest).is_empty());
        assert_eq!(tokens[0].range, 3..8);
    }

    #[test]
    fn typing_right_before_or_after_a_token_keeps_it() {
        let mut tokens = vec![token(4..9)];
        apply(&mut tokens, edit(4, 4, 5), Touch::DeleteRest);
        assert_eq!(tokens[0].range, 5..10);
        apply(&mut tokens, edit(10, 10, 11), Touch::DeleteRest);
        assert_eq!(tokens[0].range, 5..10);
    }

    #[test]
    fn typing_inside_a_token_makes_it_plain_text() {
        let mut tokens = vec![token(4..9)];
        assert!(apply(&mut tokens, edit(6, 6, 7), Touch::DeleteRest).is_empty());
        assert!(tokens.is_empty());
    }

    #[test]
    fn backspace_at_a_tokens_end_leaves_the_rest_to_delete() {
        let mut tokens = vec![token(4..9), token(12..15)];
        let leftovers = apply(&mut tokens, edit(8, 9, 8), Touch::DeleteRest);
        assert_eq!(leftovers, vec![4..8]);
        assert_eq!(tokens, vec![token(11..14)]);
    }

    #[test]
    fn delete_at_a_tokens_start_leaves_the_rest_to_delete() {
        let mut tokens = vec![token(4..9)];
        assert_eq!(
            apply(&mut tokens, edit(4, 5, 4), Touch::DeleteRest),
            vec![4..8]
        );
    }

    #[test]
    fn deleting_a_selection_across_two_tokens_leaves_both_ends() {
        let mut tokens = vec![token(0..5), token(8..13)];
        let leftovers = apply(&mut tokens, edit(3, 10, 3), Touch::DeleteRest);
        assert_eq!(leftovers, vec![3..6, 0..3]);
        assert!(tokens.is_empty());
    }

    #[test]
    fn a_replacement_over_a_token_keeps_the_text() {
        let mut tokens = vec![token(3..13), token(20..23)];
        assert!(apply(&mut tokens, edit(6, 13, 6), Touch::KeepText).is_empty());
        assert_eq!(tokens, vec![token(13..16)]);
        let mut tokens = vec![token(3..13)];
        assert!(apply(&mut tokens, edit(4, 13, 6), Touch::DeleteRest).is_empty());
        assert!(tokens.is_empty());
    }

    #[test]
    fn history_edits_avoid_cutting_tokens_when_they_can() {
        let tokens = [token(0..4)];
        assert_eq!(
            history_edit_between("@Ann", "@Annn", &tokens),
            Some(edit(4, 4, 5))
        );
        assert_eq!(
            history_edit_between("n@Ann", "nn@Ann", &[token(1..5)]),
            Some(edit(1, 1, 2))
        );
        assert_eq!(
            history_edit_between("hi @Maja Holm", "hi @Ma", &[token(3..13)]),
            Some(edit(6, 13, 6))
        );
        assert_eq!(history_edit_between("a", "a", &tokens), None);
    }

    #[test]
    fn an_edit_away_from_the_caret_is_placed_where_it_happened() {
        let old = "  hi @Maja Holm ";
        let new = "hi @Maja Holm ";
        assert_eq!(
            history_edit_between(old, new, &[token(5..15)]),
            Some(edit(0, 2, 0))
        );
    }

    #[test]
    fn indenting_moves_each_token_with_its_line() {
        let old = "@Ann hi\n@Bo yo";
        let new = "\t@Ann hi\n\t@Bo yo";
        let moved = reindented(old, new, &[token(0..4), token(8..11)]).expect("an indent");
        assert_eq!(moved, vec![token(1..5), token(10..13)]);
        let back = reindented(new, old, &moved).expect("an outdent");
        assert_eq!(back, vec![token(0..4), token(8..11)]);
        assert_eq!(
            reindented("  a\n  @B", "a\n  @B", &[token(6..8)]),
            Some(vec![token(4..6)])
        );
    }

    #[test]
    fn anything_but_an_indent_change_is_not_a_reindent() {
        assert_eq!(reindented("a\nb", "a b", &[]), None);
        assert_eq!(reindented("a\nb", " a\nbb", &[]), None);
        assert_eq!(reindented("a", "a\n", &[]), None);
    }

    #[test]
    fn invalid_tokens_are_ignored() {
        let text = "hi @Ann\n@Bo";
        let tokens = vec![
            token(3..7),
            token(5..9),
            token(6..9),
            token(8..11),
            token(9..9),
            token(9..40),
        ];
        let kept: Vec<_> = valid(text, &tokens).into_iter().map(|(i, _)| i).collect();
        assert_eq!(kept, vec![0, 3]);
    }

    #[test]
    fn trimming_and_joining_keep_tokens_on_their_text() {
        let draft = Draft {
            text: "  @Ann hi ".into(),
            tokens: vec![token(2..6)],
        };
        let trimmed = draft.trimmed();
        assert_eq!(trimmed.text, "@Ann hi");
        assert_eq!(trimmed.tokens, vec![token(0..4)]);
        let joined = Draft::new("new").joined("\n\n", trimmed);
        assert_eq!(joined.text, "new\n\n@Ann hi");
        assert_eq!(joined.token_text(&joined.tokens[0]), Some("@Ann"));
    }
}
