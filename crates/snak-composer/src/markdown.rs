use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::Range;

const MAX_INLINE_LINE: usize = 8 * 1024;
const MAX_NESTING: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Block {
    Paragraph(Vec<Range<usize>>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Code {
        open: Range<usize>,
        language: Option<Range<usize>>,
        lines: Vec<Range<usize>>,
        close: Option<Range<usize>>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ListItem {
    pub marker: Range<usize>,
    pub content: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Emphasis {
    Strong,
    Italic,
    Strike,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Inline {
    Text(Range<usize>),
    Escaped {
        backslash: usize,
        escaped: Range<usize>,
    },
    Code {
        open: Range<usize>,
        body: Range<usize>,
        close: Range<usize>,
    },
    Emphasis {
        kind: Emphasis,
        open: Range<usize>,
        children: Vec<Inline>,
        close: Range<usize>,
    },
    Link {
        label: Range<usize>,
        children: Vec<Inline>,
        url: Range<usize>,
        whole: Range<usize>,
    },
    AutoLink {
        url: Range<usize>,
        whole: Range<usize>,
    },
    Token {
        index: usize,
        range: Range<usize>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    Syntax,
    Strong,
    Italic,
    Strike,
    Code,
    Link,
    CodeBlock,
    Token,
}

struct ListMarker {
    ordered: bool,
    number: u64,
    item: ListItem,
}

fn lines(src: &str) -> Vec<Range<usize>> {
    let without_cr = |range: Range<usize>| {
        if src[range.clone()].ends_with('\r') {
            range.start..range.end - 1
        } else {
            range
        }
    };
    let mut out = Vec::new();
    let mut start = 0;
    for (i, byte) in src.bytes().enumerate() {
        if byte == b'\n' {
            out.push(without_cr(start..i));
            start = i + 1;
        }
    }
    out.push(without_cr(start..src.len()));
    out
}

fn leading_spaces(text: &str) -> usize {
    text.len() - text.trim_start_matches(' ').len()
}

fn opening_fence(src: &str, line: Range<usize>) -> Option<(Range<usize>, Option<Range<usize>>)> {
    let text = &src[line.clone()];
    let indent = leading_spaces(text);
    if indent > 3 || !text[indent..].starts_with("```") {
        return None;
    }
    let fence_end = indent + text[indent..].bytes().take_while(|&b| b == b'`').count();
    let info = &text[fence_end..];
    if info.contains('`') {
        return None;
    }
    let open = line.start + indent..line.start + fence_end;
    let word_start = fence_end + leading_spaces(info);
    let word_len = text[word_start..]
        .find(char::is_whitespace)
        .unwrap_or(text.len() - word_start);
    let language =
        (word_len > 0).then(|| line.start + word_start..line.start + word_start + word_len);
    Some((open, language))
}

fn closing_fence(src: &str, line: Range<usize>) -> Option<Range<usize>> {
    let text = &src[line.clone()];
    let indent = leading_spaces(text);
    let fence = text[indent..].trim_end();
    (indent <= 3 && fence.len() >= 3 && fence.bytes().all(|b| b == b'`'))
        .then(|| line.start + indent..line.start + indent + fence.len())
}

fn list_marker(src: &str, line: Range<usize>) -> Option<ListMarker> {
    let text = &src[line.clone()];
    let indent = text.len() - text.trim_start().len();
    let rest = &text[indent..];
    let bytes = rest.as_bytes();
    let (ordered, number, len) = match bytes.first()? {
        b'-' | b'*' | b'+' => (false, 0, 1),
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 9 || !matches!(bytes.get(digits), Some(b'.' | b')')) {
                return None;
            }
            (true, rest[..digits].parse().ok()?, digits + 1)
        }
        _ => return None,
    };
    if !matches!(bytes.get(len), Some(b' ' | b'\t')) {
        return None;
    }
    let marker_start = line.start + indent;
    Some(ListMarker {
        ordered,
        number,
        item: ListItem {
            marker: marker_start..marker_start + len,
            content: marker_start + len + 1..line.end,
        },
    })
}

pub(crate) fn blocks(src: &str) -> Vec<Block> {
    let lines = lines(src);
    let blank = |line: &Range<usize>| src[line.clone()].trim().is_empty();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].clone();
        if let Some((open, language)) = opening_fence(src, line.clone()) {
            let mut body = Vec::new();
            let mut close = None;
            i += 1;
            while i < lines.len() {
                let line = lines[i].clone();
                i += 1;
                if let Some(fence) = closing_fence(src, line.clone()) {
                    close = Some(fence);
                    break;
                }
                body.push(line);
            }
            out.push(Block::Code {
                open,
                language,
                lines: body,
                close,
            });
        } else if blank(&line) {
            i += 1;
        } else if let Some(first) = list_marker(src, line.clone()) {
            let ordered = first.ordered;
            let mut items = vec![first.item];
            i += 1;
            while let Some(next) = lines.get(i).and_then(|l| list_marker(src, l.clone())) {
                if next.ordered != ordered {
                    break;
                }
                items.push(next.item);
                i += 1;
            }
            out.push(Block::List {
                ordered,
                start: first.number,
                items,
            });
        } else {
            let mut paragraph = vec![line];
            i += 1;
            while let Some(line) = lines.get(i).cloned() {
                if blank(&line)
                    || opening_fence(src, line.clone()).is_some()
                    || list_marker(src, line.clone()).is_some()
                {
                    break;
                }
                paragraph.push(line);
                i += 1;
            }
            out.push(Block::Paragraph(paragraph));
        }
    }
    out
}

const MAX_INLINE_BYTES: usize = 64 * 1024;
const MAX_INLINE_STEPS: usize = 400_000;

pub(crate) struct Budget {
    bytes: usize,
    steps: usize,
}

impl Budget {
    pub(crate) fn new() -> Self {
        Self {
            bytes: MAX_INLINE_BYTES,
            steps: MAX_INLINE_STEPS,
        }
    }
}

/// `src` with every token's bytes replaced by `<`, so nothing inside a token
/// reads as Markdown and a bare URL ends where a token starts. Byte offsets
/// stay the same. `<` can still be escaped or open a bracketed link, so the
/// parser also checks [`InlineParser::in_token`] before taking a byte.
pub(crate) fn masked<'a>(src: &'a str, tokens: &[Range<usize>]) -> Cow<'a, str> {
    if tokens.is_empty() {
        return Cow::Borrowed(src);
    }
    let mut bytes = src.as_bytes().to_vec();
    for range in tokens {
        if let Some(inner) = bytes.get_mut(range.clone()) {
            inner.fill(b'<');
        }
    }
    String::from_utf8(bytes).map_or(Cow::Borrowed(src), Cow::Owned)
}

pub(crate) fn inlines(
    src: &str,
    tokens: &[Range<usize>],
    range: Range<usize>,
    budget: &mut Budget,
) -> Vec<Inline> {
    if range.is_empty() {
        return Vec::new();
    }
    if range.len() > MAX_INLINE_LINE || range.len() > budget.bytes {
        budget.bytes = 0;
        return vec![Inline::Text(range)];
    }
    budget.bytes -= range.len();
    let last = |byte: u8| {
        src.as_bytes()[range.clone()]
            .iter()
            .rposition(|&b| b == byte)
            .map(|at| range.start + at)
    };
    let last_closer = [last(b']'), last(b'*'), last(b'_'), last(b'~')];
    InlineParser {
        src,
        tokens,
        last_closer,
        memo: HashMap::new(),
        open_delimiters: 0,
        in_link: false,
        depth: 0,
        budget,
    }
    .scan(range.start, range.end, Stop::End)
    .0
}

type Parsed = Option<(Inline, usize)>;

#[derive(Clone, Copy)]
enum Stop {
    End,
    Closer(u8, usize),
    LabelEnd,
}

struct InlineParser<'a, 'b> {
    src: &'a str,
    tokens: &'a [Range<usize>],
    last_closer: [Option<usize>; 4],
    memo: HashMap<(usize, bool, u8), Parsed>,
    open_delimiters: u8,
    in_link: bool,
    depth: usize,
    budget: &'b mut Budget,
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn is_delimiter(c: char) -> bool {
    matches!(c, '*' | '_' | '~')
}

fn delimiter_bit(c: char) -> u8 {
    match c {
        '*' => 1,
        '_' => 2,
        '~' => 4,
        _ => 0,
    }
}

impl InlineParser<'_, '_> {
    fn scan(&mut self, start: usize, end: usize, stop: Stop) -> (Vec<Inline>, Option<usize>) {
        let mut out = Vec::new();
        let mut text = start;
        let mut k = start;
        let mut stopped = None;
        while k < end {
            if self.budget.steps == 0 {
                if !matches!(stop, Stop::End) {
                    return (out, None);
                }
                break;
            }
            self.budget.steps -= 1;
            if let Some((index, token)) = self.token_at(k, end) {
                if text < k {
                    out.push(Inline::Text(text..k));
                }
                out.push(Inline::Token {
                    index,
                    range: token.clone(),
                });
                k = token.end;
                text = k;
                continue;
            }
            let at_stop = match stop {
                Stop::End => false,
                Stop::Closer(byte, len) => k > start && self.is_closer(k, end, byte, len),
                Stop::LabelEnd => self.byte(k) == Some(b']'),
            };
            if at_stop {
                stopped = Some(k);
                break;
            }
            let skip_bracket = matches!(stop, Stop::LabelEnd) && self.byte(k) == Some(b'[');
            match (!skip_bracket).then(|| self.construct(k, end)).flatten() {
                Some((node, next)) => {
                    if text < k {
                        out.push(Inline::Text(text..k));
                    }
                    out.push(node);
                    k = next;
                    text = next;
                }
                None => k += self.char_len(k),
            }
        }
        let text_end = stopped.unwrap_or(end);
        if text < text_end {
            out.push(Inline::Text(text..text_end));
        }
        (out, stopped)
    }

    /// Whether byte `i` is part of a token, which no construct may take.
    fn in_token(&self, i: usize) -> bool {
        let after = self.tokens.partition_point(|token| token.start <= i);
        after > 0 && self.tokens[after - 1].end > i
    }

    fn token_at(&self, i: usize, end: usize) -> Option<(usize, &Range<usize>)> {
        let index = self
            .tokens
            .binary_search_by_key(&i, |token| token.start)
            .ok()?;
        let token = &self.tokens[index];
        (token.end <= end).then_some((index, token))
    }

    fn byte(&self, i: usize) -> Option<u8> {
        self.src.as_bytes().get(i).copied()
    }

    fn char_at(&self, i: usize, end: usize) -> Option<char> {
        if i >= end {
            return None;
        }
        self.src[i..].chars().next()
    }

    fn char_before(&self, i: usize) -> Option<char> {
        self.src[..i].chars().next_back()
    }

    fn char_len(&self, i: usize) -> usize {
        self.src[i..].chars().next().map_or(1, char::len_utf8)
    }

    fn run(&self, i: usize, end: usize, byte: u8) -> usize {
        self.src.as_bytes()[i..end]
            .iter()
            .take_while(|&&b| b == byte)
            .count()
    }

    fn construct(&mut self, i: usize, end: usize) -> Parsed {
        let byte = self.byte(i)?;
        if !matches!(
            byte,
            b'\\' | b'`' | b'*' | b'_' | b'~' | b'[' | b'<' | b'h' | b'H'
        ) {
            return None;
        }
        if self.depth >= MAX_NESTING || self.budget.steps == 0 {
            return None;
        }
        self.budget.steps -= 1;
        let key = (i, self.in_link, self.open_delimiters);
        if let Some(found) = self.memo.get(&key) {
            return found.clone();
        }
        self.depth += 1;
        let found = match byte {
            b'\\' => self.escaped(i, end),
            b'`' => Some(self.code(i, end)),
            b'*' | b'_' | b'~' => self.emphasis(i, end),
            b'[' if !self.in_link => self.link(i, end),
            b'<' if !self.in_link => self.bracketed_link(i, end),
            b'h' | b'H' if !self.in_link => self.autolink(i, end),
            _ => None,
        };
        self.depth -= 1;
        self.memo.insert(key, found.clone());
        found
    }

    fn escaped(&self, i: usize, end: usize) -> Parsed {
        if self.in_token(i + 1) {
            return None;
        }
        let c = self
            .char_at(i + 1, end)
            .filter(char::is_ascii_punctuation)?;
        let next = i + 1 + c.len_utf8();
        Some((
            Inline::Escaped {
                backslash: i,
                escaped: i + 1..next,
            },
            next,
        ))
    }

    fn code(&mut self, i: usize, end: usize) -> (Inline, usize) {
        let run = self.run(i, end, b'`');
        let mut k = i + run;
        while k < end && self.budget.steps > 0 {
            self.budget.steps -= 1;
            if self.byte(k) == Some(b'`') {
                let close = self.run(k, end, b'`');
                if close == run {
                    let node = Inline::Code {
                        open: i..i + run,
                        body: i + run..k,
                        close: k..k + close,
                    };
                    return (node, k + close);
                }
                k += close;
            } else {
                k += 1;
            }
        }
        (Inline::Text(i..i + run), i + run)
    }

    fn emphasis(&mut self, i: usize, end: usize) -> Parsed {
        let byte = self.byte(i)?;
        if self.byte(i + 1) == Some(byte)
            && let Some(found) = self.delimited(i, end, byte, 2)
        {
            return Some(found);
        }
        if byte == b'~' {
            return None;
        }
        self.delimited(i, end, byte, 1)
    }

    fn delimited(&mut self, i: usize, end: usize, byte: u8, len: usize) -> Parsed {
        let kind = match (byte, len) {
            (b'~', 2) => Emphasis::Strike,
            (b'~', _) => return None,
            (_, 2) => Emphasis::Strong,
            _ => Emphasis::Italic,
        };
        let open_end = i + len;
        let next = self.char_at(open_end, end)?;
        if next.is_whitespace() || next == char::from(byte) {
            return None;
        }
        if byte == b'_' && self.char_before(i).is_some_and(char::is_alphanumeric) {
            return None;
        }
        if self
            .last_closer_of(byte)
            .is_none_or(|last| last < open_end + 1)
        {
            return None;
        }
        let was_open = self.open_delimiters;
        self.open_delimiters |= delimiter_bit(char::from(byte));
        let (children, close) = self.scan(open_end, end, Stop::Closer(byte, len));
        self.open_delimiters = was_open;
        let close = close?;
        if self.src[open_end..close].chars().all(is_delimiter) {
            return None;
        }
        let node = Inline::Emphasis {
            kind,
            open: i..open_end,
            children,
            close: close..close + len,
        };
        Some((node, close + len))
    }

    fn is_closer(&self, k: usize, end: usize, byte: u8, len: usize) -> bool {
        if k + len > end || self.src.as_bytes()[k..k + len].iter().any(|&b| b != byte) {
            return false;
        }
        let before = self.char_before(k);
        if before.is_none_or(char::is_whitespace) {
            return false;
        }
        let after = self.char_at(k + len, end);
        let delimiter = char::from(byte);
        if len == 1 && (after == Some(delimiter) || before == Some(delimiter)) {
            return false;
        }
        !(byte == b'_' && after.is_some_and(char::is_alphanumeric))
    }

    fn last_closer_of(&self, byte: u8) -> Option<usize> {
        let slot = match byte {
            b']' => 0,
            b'*' => 1,
            b'_' => 2,
            _ => 3,
        };
        self.last_closer[slot]
    }

    fn link(&mut self, i: usize, end: usize) -> Parsed {
        if self.last_closer_of(b']').is_none_or(|last| last <= i) {
            return None;
        }
        let was_in_link = std::mem::replace(&mut self.in_link, true);
        let (children, label_end) = self.scan(i + 1, end, Stop::LabelEnd);
        self.in_link = was_in_link;
        let label_end = label_end?;
        if self.byte(label_end + 1) != Some(b'(') || label_end + 1 >= end {
            return None;
        }
        let url_start = label_end + 2;
        let mut depth = 0usize;
        let mut k = url_start;
        let url_end = loop {
            let c = self.char_at(k, end)?;
            if !self.charge(1) || self.in_token(k) {
                return None;
            }
            match c {
                ')' if depth == 0 => break k,
                ')' => depth -= 1,
                '(' => depth += 1,
                c if c.is_whitespace() => return None,
                _ => {}
            }
            k += c.len_utf8();
        };
        if url_end == url_start {
            return None;
        }
        let node = Inline::Link {
            label: i + 1..label_end,
            children,
            url: url_start..url_end,
            whole: i..url_end + 1,
        };
        Some((node, url_end + 1))
    }

    fn bracketed_link(&mut self, i: usize, end: usize) -> Parsed {
        let (Inline::AutoLink { url, .. }, next) = self.autolink(i + 1, end)? else {
            return None;
        };
        (self.byte(next) == Some(b'>') && next < end).then(|| {
            let whole = i..next + 1;
            (Inline::AutoLink { url, whole }, next + 1)
        })
    }

    fn charge(&mut self, steps: usize) -> bool {
        if self.budget.steps < steps {
            self.budget.steps = 0;
            return false;
        }
        self.budget.steps -= steps;
        true
    }

    fn autolink(&mut self, i: usize, end: usize) -> Parsed {
        if self.char_before(i).is_some_and(char::is_alphanumeric) {
            return None;
        }
        let rest = &self.src[i..end];
        let prefix = if starts_with_ignore_case(rest, "https://") {
            "https://".len()
        } else if starts_with_ignore_case(rest, "http://") {
            "http://".len()
        } else {
            return None;
        };
        let mut stop = rest
            .find(|c: char| c.is_whitespace() || c == '<' || c == '>')
            .unwrap_or(rest.len());
        if !self.charge(stop) {
            return None;
        }
        let mut open_parens = rest[..stop].matches('(').count();
        let mut close_parens = rest[..stop].matches(')').count();
        while let Some(last) = rest[..stop].chars().next_back() {
            let trailing = match last {
                '.' | ',' | ':' | ';' | '!' | '?' | '\'' | '"' => true,
                c if is_delimiter(c) => self.open_delimiters & delimiter_bit(c) != 0,
                ')' => close_parens > open_parens,
                _ => false,
            };
            if !trailing {
                break;
            }
            match last {
                ')' => close_parens -= 1,
                '(' => open_parens -= 1,
                _ => {}
            }
            stop -= last.len_utf8();
        }
        (stop > prefix).then(|| {
            let url = i..i + stop;
            (
                Inline::AutoLink {
                    url: url.clone(),
                    whole: url,
                },
                i + stop,
            )
        })
    }
}

fn trimmed(src: &str, range: Range<usize>) -> Range<usize> {
    let text = &src[range.clone()];
    let start = range.start + (text.len() - text.trim_start().len());
    start..start + text.trim().len()
}

fn all_blank(src: &str, lines: &[Range<usize>]) -> bool {
    lines.iter().all(|line| src[line.clone()].trim().is_empty())
}

/// Styling for the composer. `tokens` must be sorted, valid and disjoint.
pub(crate) fn marks(source: &str, tokens: &[Range<usize>]) -> Vec<(Range<usize>, Mark)> {
    let src = &*masked(source, tokens);
    let mut out = Vec::new();
    let mut budget = Budget::new();
    for block in blocks(src) {
        match block {
            Block::Paragraph(lines) => {
                for line in lines {
                    inline_marks(
                        &inlines(src, tokens, trimmed(src, line), &mut budget),
                        &mut out,
                    );
                }
            }
            Block::List { items, .. } => {
                for item in items {
                    out.push((item.marker, Mark::Syntax));
                    inline_marks(
                        &inlines(src, tokens, trimmed(src, item.content), &mut budget),
                        &mut out,
                    );
                }
            }
            Block::Code {
                open,
                language,
                lines,
                close,
            } => {
                if all_blank(src, &lines) {
                    continue;
                }
                let block_end = close
                    .as_ref()
                    .map(|c| c.end)
                    .or_else(|| lines.last().map(|l| l.end))
                    .unwrap_or(open.end)
                    .max(language.as_ref().map_or(open.end, |l| l.end));
                out.push((open.start..block_end, Mark::CodeBlock));
                out.push((
                    open.start..language.map_or(open.end, |l| l.end),
                    Mark::Syntax,
                ));
                if let Some(close) = close {
                    out.push((close, Mark::Syntax));
                }
            }
        }
    }
    out
}

fn inline_marks(nodes: &[Inline], out: &mut Vec<(Range<usize>, Mark)>) {
    for node in nodes {
        match node {
            Inline::Text(_) => {}
            Inline::Escaped { backslash, .. } => {
                out.push((*backslash..backslash + 1, Mark::Syntax))
            }
            Inline::Code { open, close, .. } => {
                out.push((open.start..close.end, Mark::Code));
                out.push((open.clone(), Mark::Syntax));
                out.push((close.clone(), Mark::Syntax));
            }
            Inline::Emphasis {
                kind,
                open,
                children,
                close,
            } => {
                let mark = match kind {
                    Emphasis::Strong => Mark::Strong,
                    Emphasis::Italic => Mark::Italic,
                    Emphasis::Strike => Mark::Strike,
                };
                out.push((open.start..close.end, mark));
                out.push((open.clone(), Mark::Syntax));
                out.push((close.clone(), Mark::Syntax));
                inline_marks(children, out);
            }
            Inline::Link {
                label,
                children,
                whole,
                ..
            } => {
                out.push((whole.start..label.start, Mark::Syntax));
                out.push((label.clone(), Mark::Link));
                out.push((label.end..whole.end, Mark::Syntax));
                inline_marks(children, out);
            }
            Inline::AutoLink { url, whole } => {
                out.push((whole.start..url.start, Mark::Syntax));
                out.push((url.clone(), Mark::Link));
                out.push((url.end..whole.end, Mark::Syntax));
            }
            Inline::Token { range, .. } => out.push((range.clone(), Mark::Token)),
        }
    }
}

/// Converts Markdown from the composer to HTML.
///
/// Every piece of text is escaped, so the result holds no markup the user
/// typed. A link whose URL `allow_link` rejects stays as its literal Markdown
/// text. Line breaks inside a paragraph become `<br>`; fenced code becomes
/// `<pre class="language-x"><code>` with `<br>` between its lines.
pub fn to_html(source: &str, allow_link: impl Fn(&str) -> bool) -> String {
    to_html_with(source, &[], &allow_link, &mut |_, _| {})
}

/// [`to_html`] with each token written by `token_html`, which gets the token's
/// position in `tokens`. Tokens inside code are written as plain text.
/// `tokens` must be sorted, valid and disjoint.
pub(crate) fn to_html_with(
    source: &str,
    tokens: &[Range<usize>],
    allow_link: &dyn Fn(&str) -> bool,
    token_html: &mut dyn FnMut(usize, &mut String),
) -> String {
    let parsed = &*masked(source, tokens);
    let mut html = Html {
        src: source,
        allow_link,
        token_html,
    };
    let mut out = String::with_capacity(source.len() + 16);
    let mut budget = Budget::new();
    for block in blocks(parsed) {
        match block {
            Block::Paragraph(lines) => {
                out.push_str("<p>");
                for (n, line) in lines.into_iter().enumerate() {
                    if n > 0 {
                        out.push_str("<br>");
                    }
                    let line = trimmed(parsed, line);
                    html.inline(&inlines(parsed, tokens, line, &mut budget), &mut out);
                }
                out.push_str("</p>");
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                let tag = if ordered { "ol" } else { "ul" };
                out.push('<');
                out.push_str(tag);
                if ordered && start != 1 {
                    let _ = write!(out, " start=\"{start}\"");
                }
                out.push('>');
                for item in items {
                    out.push_str("<li>");
                    let content = trimmed(parsed, item.content);
                    html.inline(&inlines(parsed, tokens, content, &mut budget), &mut out);
                    out.push_str("</li>");
                }
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
            Block::Code {
                open,
                language,
                lines,
                close,
            } => {
                if all_blank(source, &lines) {
                    let end = close
                        .map(|c| c.end)
                        .or_else(|| lines.last().map(|l| l.end))
                        .unwrap_or(source.len());
                    out.push_str("<p>");
                    let raw: Vec<&str> = source[open.start..end]
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .collect();
                    for (n, line) in raw.into_iter().enumerate() {
                        if n > 0 {
                            out.push_str("<br>");
                        }
                        escape(line, &mut out);
                    }
                    out.push_str("</p>");
                    continue;
                }
                out.push_str("<pre");
                let language = language.map(|range| &source[range]).filter(|name| {
                    name.chars().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, '+' | '#' | '-' | '_' | '.')
                    })
                });
                if let Some(language) = language {
                    let _ = write!(out, " class=\"language-{}\"", language.to_ascii_lowercase());
                }
                out.push_str("><code>");
                for (n, line) in lines.into_iter().enumerate() {
                    if n > 0 {
                        out.push_str("<br>");
                    }
                    escape(&source[line], &mut out);
                }
                out.push_str("</code></pre>");
            }
        }
    }
    out
}

struct Html<'a> {
    src: &'a str,
    allow_link: &'a dyn Fn(&str) -> bool,
    token_html: &'a mut dyn FnMut(usize, &mut String),
}

impl Html<'_> {
    fn inline(&mut self, nodes: &[Inline], out: &mut String) {
        let src = self.src;
        for node in nodes {
            match node {
                Inline::Text(range) => escape(&src[range.clone()], out),
                Inline::Escaped { escaped, .. } => escape(&src[escaped.clone()], out),
                Inline::Code { body, .. } => {
                    out.push_str("<code>");
                    escape(&src[body.clone()], out);
                    out.push_str("</code>");
                }
                Inline::Emphasis { kind, children, .. } => {
                    let tag = match kind {
                        Emphasis::Strong => "b",
                        Emphasis::Italic => "i",
                        Emphasis::Strike => "s",
                    };
                    let _ = write!(out, "<{tag}>");
                    self.inline(children, out);
                    let _ = write!(out, "</{tag}>");
                }
                Inline::Link {
                    label,
                    children,
                    url,
                    whole,
                } => {
                    let url = &src[url.clone()];
                    if !(self.allow_link)(url) {
                        escape(&src[whole.clone()], out);
                        continue;
                    }
                    anchor_open(url, out);
                    if label.is_empty() {
                        escape(url, out);
                    } else {
                        self.inline(children, out);
                    }
                    out.push_str("</a>");
                }
                Inline::AutoLink { url, .. } => {
                    let url = &src[url.clone()];
                    if (self.allow_link)(url) {
                        anchor_open(url, out);
                        escape(url, out);
                        out.push_str("</a>");
                    } else {
                        escape(url, out);
                    }
                }
                Inline::Token { index, .. } => (self.token_html)(*index, out),
            }
        }
    }
}

fn anchor_open(url: &str, out: &mut String) {
    out.push_str("<a href=\"");
    escape(url, out);
    out.push_str("\">");
}

pub(crate) fn escape(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(source: &str) -> String {
        to_html(source, |url| {
            url.starts_with("https://") || url.starts_with("http://")
        })
    }

    fn marked(source: &str, mark: Mark) -> Vec<&str> {
        marks(source, &[])
            .into_iter()
            .filter(|(_, m)| *m == mark)
            .map(|(range, _)| &source[range])
            .collect()
    }

    fn with_tokens(source: &str, tokens: &[Range<usize>]) -> String {
        to_html_with(
            source,
            tokens,
            &|url| url.starts_with("https://"),
            &mut |index, out| {
                let _ = write!(out, "<t{index}>");
            },
        )
    }

    fn with_token(source: &str, token: Range<usize>) -> String {
        with_tokens(source, std::slice::from_ref(&token))
    }

    #[test]
    fn tokens_are_written_by_the_caller() {
        assert_eq!(
            with_tokens("hi @Ann and @Bo", &[3..7, 12..15]),
            "<p>hi <t0> and <t1></p>"
        );
    }

    #[test]
    fn markdown_inside_a_token_is_not_parsed() {
        assert_eq!(with_token("@Ann_*B*_ x_", 0..9), "<p><t0> x_</p>");
        assert_eq!(with_token("@`a b x`", 0..5), "<p><t0> x`</p>");
        assert_eq!(with_token("- @x", 2..4), "<ul><li><t0></li></ul>");
    }

    #[test]
    fn markdown_around_a_token_still_formats() {
        assert_eq!(with_token("_@Ann_ hi", 1..5), "<p><i><t0></i> hi</p>");
        assert_eq!(
            with_token("[see @Ann](https://a.b)", 5..9),
            r#"<p><a href="https://a.b">see <t0></a></p>"#
        );
    }

    #[test]
    fn a_bare_url_ends_where_a_token_starts() {
        assert_eq!(
            with_token("https://a.b@Ann", 11..15),
            r#"<p><a href="https://a.b">https://a.b</a><t0></p>"#
        );
    }

    #[test]
    fn a_backslash_before_a_token_stays_text() {
        assert_eq!(with_token("\\@Ann", 1..5), "<p>\\<t0></p>");
        assert_eq!(with_token("\\éclair", 1..8), "<p>\\<t0></p>");
        assert_eq!(with_token("x \\😀 y", 3..7), "<p>x \\<t0> y</p>");
        let source = "\\éclair";
        let found: Vec<_> = marks(source, std::slice::from_ref(&(1..8)))
            .into_iter()
            .map(|(range, mark)| (&source[range], mark))
            .collect();
        assert_eq!(found, [("éclair", Mark::Token)]);
    }

    #[test]
    fn a_link_url_never_runs_into_a_token() {
        assert_eq!(
            with_token("[a](https://x@Ann)", 13..17),
            r#"<p>[a](<a href="https://x">https://x</a><t0>)</p>"#
        );
    }

    #[test]
    fn tokens_in_code_stay_text() {
        assert_eq!(with_token("`@Ann`", 1..5), "<p><code>@Ann</code></p>");
        assert_eq!(
            with_token("```\n@Ann\n```", 4..8),
            "<pre><code>@Ann</code></pre>"
        );
    }

    #[test]
    fn tokens_are_marked_for_styling() {
        let source = "**@Ann** hi";
        let found: Vec<_> = marks(source, std::slice::from_ref(&(2..6)))
            .into_iter()
            .filter(|(_, m)| *m == Mark::Token)
            .map(|(range, _)| &source[range])
            .collect();
        assert_eq!(found, ["@Ann"]);
    }

    #[test]
    fn plain_text_is_escaped() {
        assert_eq!(
            html("a < b & \"c\" <script>alert(1)</script>"),
            "<p>a &lt; b &amp; &quot;c&quot; &lt;script&gt;alert(1)&lt;/script&gt;</p>"
        );
    }

    #[test]
    fn empty_source_is_empty_html() {
        assert_eq!(html(""), "");
        assert_eq!(html("  \n\n "), "");
    }

    #[test]
    fn line_breaks_and_paragraphs() {
        assert_eq!(html("one\ntwo\n\nthree"), "<p>one<br>two</p><p>three</p>");
        assert_eq!(html("crlf\r\nline"), "<p>crlf<br>line</p>");
    }

    #[test]
    fn inline_styles() {
        assert_eq!(
            html("**bold** _italic_ *also* ~~gone~~ `x < y`"),
            "<p><b>bold</b> <i>italic</i> <i>also</i> <s>gone</s> <code>x &lt; y</code></p>"
        );
    }

    #[test]
    fn nested_styles() {
        assert_eq!(
            html("**bold _and italic_**"),
            "<p><b>bold <i>and italic</i></b></p>"
        );
        assert_eq!(html("*a **b** c*"), "<p><i>a <b>b</b> c</i></p>");
    }

    #[test]
    fn snake_case_and_lone_delimiters_stay_literal() {
        assert_eq!(html("my_var_name"), "<p>my_var_name</p>");
        assert_eq!(html("2 * 3 * 4"), "<p>2 * 3 * 4</p>");
        assert_eq!(html("**not closed"), "<p>**not closed</p>");
        assert_eq!(html("** spaced **"), "<p>** spaced **</p>");
    }

    #[test]
    fn code_spans_keep_their_contents_literal() {
        assert_eq!(html("`**x**`"), "<p><code>**x**</code></p>");
        assert_eq!(html("``a ` b``"), "<p><code>a ` b</code></p>");
        assert_eq!(html("```one line```"), "<p><code>one line</code></p>");
        assert_eq!(html("`unclosed"), "<p>`unclosed</p>");
    }

    #[test]
    fn backslash_escapes() {
        assert_eq!(html(r"\*not italic\*"), "<p>*not italic*</p>");
        assert_eq!(html(r"a\b"), r"<p>a\b</p>");
    }

    #[test]
    fn fenced_code_blocks() {
        assert_eq!(
            html("Try:\n```rust\nlet a = 1 < 2;\n  **x**\n```\nafter"),
            "<p>Try:</p><pre class=\"language-rust\"><code>let a = 1 &lt; 2;<br>  **x**</code></pre><p>after</p>"
        );
        assert_eq!(html("```\nopen"), "<pre><code>open</code></pre>");
        assert_eq!(
            html("```\" onclick=\"x\nhi\n```"),
            "<pre><code>hi</code></pre>"
        );
    }

    #[test]
    fn lists() {
        assert_eq!(
            html("- one\n* **two**\n\n3. three\n4. four"),
            "<ul><li>one</li><li><b>two</b></li></ul><ol start=\"3\"><li>three</li><li>four</li></ol>"
        );
        assert_eq!(html("1. a\n2. b"), "<ol><li>a</li><li>b</li></ol>");
        assert_eq!(html("-not a list"), "<p>-not a list</p>");
    }

    #[test]
    fn links() {
        assert_eq!(
            html("see [the docs](https://example.com/a_b?x=1&y=2) now"),
            "<p>see <a href=\"https://example.com/a_b?x=1&amp;y=2\">the docs</a> now</p>"
        );
        assert_eq!(
            html("[**bold** link](https://example.com)"),
            "<p><a href=\"https://example.com\"><b>bold</b> link</a></p>"
        );
        assert_eq!(
            html("[](https://example.com)"),
            "<p><a href=\"https://example.com\">https://example.com</a></p>"
        );
        assert_eq!(
            html("[wiki](https://en.wikipedia.org/wiki/Rust_(language))"),
            "<p><a href=\"https://en.wikipedia.org/wiki/Rust_(language)\">wiki</a></p>"
        );
    }

    #[test]
    fn unsafe_links_stay_text() {
        assert_eq!(
            html("[click](javascript:alert(1))"),
            "<p>[click](javascript:alert(1))</p>"
        );
        assert_eq!(
            html("[x](file:///etc/passwd)"),
            "<p>[x](file:///etc/passwd)</p>"
        );
    }

    #[test]
    fn link_attributes_are_escaped() {
        assert_eq!(
            html("[x](https://a.b/?q=\"><script>)"),
            "<p><a href=\"https://a.b/?q=&quot;&gt;&lt;script&gt;\">x</a></p>"
        );
    }

    #[test]
    fn bare_urls_become_links() {
        assert_eq!(
            html("go to https://example.com/x. Or (http://a.b/c)!"),
            "<p>go to <a href=\"https://example.com/x\">https://example.com/x</a>. Or (<a href=\"http://a.b/c\">http://a.b/c</a>)!</p>"
        );
        assert_eq!(
            html("**https://example.com**"),
            "<p><b><a href=\"https://example.com\">https://example.com</a></b></p>"
        );
        assert_eq!(html("xhttps://example.com"), "<p>xhttps://example.com</p>");
    }

    #[test]
    fn marks_cover_markers_and_styled_text() {
        let source = "**hi** _there_ `c`";
        assert_eq!(marked(source, Mark::Strong), ["**hi**"]);
        assert_eq!(marked(source, Mark::Italic), ["_there_"]);
        assert_eq!(marked(source, Mark::Code), ["`c`"]);
        assert_eq!(
            marked(source, Mark::Syntax),
            ["**", "**", "_", "_", "`", "`"]
        );
    }

    #[test]
    fn marks_for_links_lists_and_blocks() {
        let source = "- [docs](https://x.y)\n```sh\nls\n```";
        assert_eq!(marked(source, Mark::Link), ["docs"]);
        assert_eq!(
            marked(source, Mark::Syntax),
            ["-", "[", "](https://x.y)", "```sh", "```"]
        );
        assert_eq!(marked(source, Mark::CodeBlock), ["```sh\nls\n```"]);
    }

    #[test]
    fn multibyte_text_keeps_char_boundaries() {
        assert_eq!(
            html("**æøå** _ü_ `€`"),
            "<p><b>æøå</b> <i>ü</i> <code>€</code></p>"
        );
        let _ = marks("*é\u{301}* [ø](https://ø.dk) ```", &[]);
    }

    fn finishes_quickly(source: &str) {
        let started = std::time::Instant::now();
        let _ = html(source);
        let _ = marks(source, &[]);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "took {elapsed:?} for {} bytes",
            source.len()
        );
    }

    #[test]
    fn long_delimiter_runs_finish_quickly() {
        finishes_quickly(&"*".repeat(8000));
        finishes_quickly(&"_".repeat(8000));
        finishes_quickly(&"~".repeat(8000));
        finishes_quickly(&"`".repeat(8000));
        finishes_quickly(&vec!["*".repeat(8000); 10].join("\n"));
    }

    #[test]
    fn deep_nesting_on_many_lines_finishes_quickly() {
        let nested = format!("{}x{}", "*a ".repeat(16), " a*".repeat(16));
        finishes_quickly(&vec![nested; 20].join("\n"));
        let mixed = "*a _b [c `d **e ~~f ".repeat(400);
        finishes_quickly(&mixed);
        finishes_quickly(&[mixed.as_str(); 10].join("\n"));
        finishes_quickly(&"[".repeat(8000));
        finishes_quickly(&"<https://a.b ".repeat(600));
        finishes_quickly(&"[](".repeat(21_000));
        finishes_quickly(&vec!["[](".repeat(2_700); 8].join("\n"));
        finishes_quickly(&vec!["(https://".repeat(900); 8].join("\n"));
    }

    #[test]
    fn the_box_and_the_html_spend_the_budget_alike() {
        let line = format!("**b**{}", " ".repeat(100));
        let source = vec![line; 700].join("\n");
        let bold_in_box = marked(&source, Mark::Strong).len();
        let bold_sent = html(&source).matches("<b>").count();
        assert_eq!(bold_in_box, bold_sent);
    }

    #[test]
    fn an_empty_code_fence_is_not_styled_as_code() {
        assert!(marked("```", Mark::CodeBlock).is_empty());
        assert!(marked("```", Mark::Syntax).is_empty());
        assert_eq!(marked("```\nx", Mark::CodeBlock), ["```\nx"]);
    }

    #[test]
    fn past_the_budget_text_stays_plain() {
        let line = "**b** ".repeat(1000);
        let source = vec![line.as_str(); 20].join("\n");
        let out = html(&source);
        assert!(out.starts_with("<p><b>b</b>"));
        assert!(out.ends_with("**b**</p>"));
    }

    #[test]
    fn delimiter_runs_stay_literal() {
        assert_eq!(html("pw ********"), "<p>pw ********</p>");
        assert_eq!(html("******"), "<p>******</p>");
        assert_eq!(html("~~~~~~"), "<p>~~~~~~</p>");
        assert_eq!(html("____"), "<p>____</p>");
        assert_eq!(html("**_**"), "<p>**_**</p>");
    }

    #[test]
    fn bracketed_urls_drop_their_brackets() {
        assert_eq!(
            html("see <https://x.y/a> now"),
            "<p>see <a href=\"https://x.y/a\">https://x.y/a</a> now</p>"
        );
        assert_eq!(marked("<https://x.y>", Mark::Syntax), ["<", ">"]);
    }

    #[test]
    fn urls_keep_trailing_delimiters_unless_they_close_emphasis() {
        assert_eq!(
            html("https://a.b/_x_"),
            "<p><a href=\"https://a.b/_x_\">https://a.b/_x_</a></p>"
        );
        assert_eq!(
            html("my_var https://a.b/x_"),
            "<p>my_var <a href=\"https://a.b/x_\">https://a.b/x_</a></p>"
        );
        assert_eq!(
            html("_see https://a.b/x_"),
            "<p><i>see <a href=\"https://a.b/x\">https://a.b/x</a></i></p>"
        );
    }

    #[test]
    fn an_empty_code_fence_is_text() {
        assert_eq!(html("```"), "<p>```</p>");
        assert_eq!(html("```\n\n```"), "<p>```<br>```</p>");
        assert_eq!(html("```rust"), "<p>```rust</p>");
    }
}
