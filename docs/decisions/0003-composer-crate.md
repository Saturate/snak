# 0003: The composer is its own crate, built on GPUI Kit's code editor

Status: accepted

## Context

The compose box was a plain `TextareaState` that sent text (#2). It should format Markdown as you type, the way Slack and Zed do, while the `**`, `_` and backticks stay in the text and stay editable. The issue asks for this as a crate other GPUI apps can use, so it can't know about Teams or Snak's chat model.

GPUI Kit 0.7.3 styles ranges of text (`TextDecorationCollection`, `RangeDecorationCollection`) only on `EditorState`, its code-editor input. `TextareaState` has no styling hook, and the mode trait that would add one is sealed. A textarea with styling would mean vendoring and patching `gpui-base`.

The workspace has no Markdown parser of its own. `markdown` 1.0 is in `Cargo.lock` only as a dependency of `gpui-component`.

## Decision

1. **`crates/snak-composer`** holds the composer and depends on `gpui-kit` alone. `scripts/check.sh` fails if it depends on any other workspace crate. Only `snak-app` depends on it.
2. **Its API is small:** `Composer` (an entity to render), `Composer::new(placeholder, ..)`, `markdown()` and `set_markdown()` for the source, `cursor()`, `insert()` and `replace_range()` for add-ons that edit at the caret (Snak's emoji shortcodes), `focus()`, `Focusable`, and `ComposerEvent::{Submit, Change}`. An add-on that takes keys first, like a suggestion list, captures the input actions (`Enter`, `Escape`, `MoveUp`, ...) on an element around the composer; the composer needs no hook for that. `to_html(source, allow_link)` turns the source into HTML; the caller decides which links are allowed.
3. **It wraps `EditorState`** with line numbers, folding, auto-close and smart indent off, a prose font, and its own frame. GPUI Kit's editor can't auto-grow, so the composer shapes its text with GPUI's text system at the width of the last layout and sets its own height, up to 8 lines.
4. **A hand-written parser** in `snak-composer/src/markdown.rs` reads paragraphs, `-`/`*`/`+` and numbered lists, fenced code, `**bold**`, `_italic_`/`*italic*`, `~~strike~~`, inline code, `[label](url)`, bare `http(s)://` links and backslash escapes. Inline spans never cross a line. One parse feeds both the live styling and the HTML, so what the box shows is what gets sent. The parse runs on every keystroke, so it has a budget: past 64 KiB of text or 400,000 steps in one message, the rest stays plain text.
5. **Tokens** hold text that edits as one piece, such as an @mention (#3). `insert_token(range, text, key)` puts one in; the composer keeps each token's byte range and an opaque `key` the caller chose, and moves the ranges on every change by diffing the text against the last known text, with the caret to tell equal characters apart. The diff alone can't tell a deletion from a replacement, so the composer catches the editor's actions before they run and notes what the next change is: the delete actions (Backspace, Delete, the word and line deletes, Cut) take the rest of a token they cut into with them; anything else that cuts into a token (typing, a replacement over a selection, paste, undo, redo) leaves its text as plain text. Backspace at a token's end and Delete at its start remove the whole token as one edit. Undo, redo, indent and outdent change text away from the caret, so for those the composer places the edit where it cuts no token if it can. `draft()` and `set_draft()` save and restore text with its tokens, and `draft_to_html(draft, allow_link, token_html)` asks the caller for each token's HTML, so the composer knows nothing about what a token means. The parser reads a copy of the text with each token's bytes replaced by `<`, so nothing inside a token reads as Markdown and a bare URL ends where a token starts. `<` can still be escaped or end up in a link's URL, so those constructs refuse a byte inside a token. A token inside code stays plain text.
6. **Sending goes through `ChatBackend::send_html`**, which takes the HTML and the typed text and falls back to `send` with the text. `snak-app` converts with `is_safe_link` as the link filter; `snak-teams` posts the HTML as it is, and `snak-demo` stores it. Mentions are tokens keyed by person id: `snak-app` asks `ChatBackend::mention_html` for each one's markup (a Teams mention span in `snak-teams`) and passes the `Mention` list to `send_html`, which `snak-teams` turns into the message's `mentions` property.

## Consequences

- Any GPUI app can take the composer without pulling in Snak.
- The composer inherits code-editor behaviour: Tab inserts a tab, and a new line keeps the previous line's indent.
- Bold, italic, strike, colours, underline and backgrounds are all a highlight can change. Inline code can't switch to a monospace font, and nothing can change size (no headings).
- Undo can bring back a deleted token's text, but as plain text: the token itself isn't in the editor's undo history. A deletion that cuts into a token any other way (a selection, a word delete) removes the rest as a second edit, so it takes two undos to reverse.
- The editor allows several cursors (cmd-alt-up/down, alt-click), and the composer can neither turn that off nor see how many cursors there are: GPUI Kit doesn't export those actions or a cursor count. With several cursors, Backspace at a token's end deletes only the token at the active cursor, and other edits are placed at the active cursor. GPUI Kit's input has inline tokens of its own that its undo history knows about; moving to them is the fix if this matters.
- Editing a sent message still uses a plain textarea and sends text, which flattens its formatting (#116).
- Revisit if GPUI Kit gives `TextareaState` decorations or auto-grow to the editor, or if the parser grows past the listed constructs; then a full parser (`markdown`, already in the lock file) is the next step.
