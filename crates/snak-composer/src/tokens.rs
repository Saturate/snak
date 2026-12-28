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

fn floor_boundary(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Moves `tokens` past `edit`. A token the edit types into becomes plain text;
/// a token the edit deletes or replaces part of is dropped, and the ranges of
/// what's left of it in the new text are returned, last first, for deleting.
pub(crate) fn apply(tokens: &mut Vec<Token>, edit: Edit) -> Vec<Range<usize>> {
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
        if edit.start == edit.old_end {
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
        assert!(apply(&mut tokens, edit(0, 0, 2)).is_empty());
        assert_eq!(tokens[0].range, 6..11);
        assert!(apply(&mut tokens, edit(0, 3, 0)).is_empty());
        assert_eq!(tokens[0].range, 3..8);
    }

    #[test]
    fn typing_right_before_or_after_a_token_keeps_it() {
        let mut tokens = vec![token(4..9)];
        apply(&mut tokens, edit(4, 4, 5));
        assert_eq!(tokens[0].range, 5..10);
        apply(&mut tokens, edit(10, 10, 11));
        assert_eq!(tokens[0].range, 5..10);
    }

    #[test]
    fn typing_inside_a_token_makes_it_plain_text() {
        let mut tokens = vec![token(4..9)];
        assert!(apply(&mut tokens, edit(6, 6, 7)).is_empty());
        assert!(tokens.is_empty());
    }

    #[test]
    fn backspace_at_a_tokens_end_leaves_the_rest_to_delete() {
        let mut tokens = vec![token(4..9), token(12..15)];
        let leftovers = apply(&mut tokens, edit(8, 9, 8));
        assert_eq!(leftovers, vec![4..8]);
        assert_eq!(tokens, vec![token(11..14)]);
    }

    #[test]
    fn delete_at_a_tokens_start_leaves_the_rest_to_delete() {
        let mut tokens = vec![token(4..9)];
        assert_eq!(apply(&mut tokens, edit(4, 5, 4)), vec![4..8]);
    }

    #[test]
    fn a_selection_across_two_tokens_leaves_both_ends() {
        let mut tokens = vec![token(0..5), token(8..13)];
        let leftovers = apply(&mut tokens, edit(3, 10, 4));
        assert_eq!(leftovers, vec![4..7, 0..3]);
        assert!(tokens.is_empty());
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
