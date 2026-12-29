//! A compose box for GPUI that formats Markdown as you type.
//!
//! `**bold**`, `_italic_`, `~~strike~~`, `` `code` ``, fenced code blocks,
//! lists and links are styled in place while their characters stay in the
//! text, so what you see is what you edit. [`Composer::markdown`] returns the
//! source and [`to_html`] turns it into HTML when sending.
//!
//! [`Composer::insert_token`] puts in a [`Token`], such as a mention, that
//! edits as one piece; [`Composer::draft`] returns the source with its tokens
//! and [`draft_to_html`] lets the caller write each token's HTML.

mod markdown;
mod tokens;

use std::ops::Range;

use gpui_kit::component::{
    ActiveTheme as _, ThemeStyled as _,
    input::{
        Backspace, Cut, Delete, DeleteToBeginningOfLine, DeleteToEndOfLine, DeleteToNextWordEnd,
        DeleteToPreviousWordStart, Editor, EditorState, Indent, IndentInline, InputEvent, Outdent,
        OutdentInline, RangeDecoration, RangeDecorationCollection, RangeDecorationStyle, Redo,
        TextDecoration, TextDecorationCollection, Undo,
    },
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub use markdown::to_html;
pub use tokens::{Draft, Token};

/// [`to_html`] for a [`Draft`], with each token written by `token_html`, which
/// gets the token and its text and returns escaped HTML. A token inside code
/// stays plain text and `token_html` isn't called for it; tokens that don't fit
/// the text, or overlap, are ignored.
pub fn draft_to_html(
    draft: &Draft,
    allow_link: impl Fn(&str) -> bool,
    mut token_html: impl FnMut(&Token, &str) -> String,
) -> String {
    let valid = tokens::valid(&draft.text, &draft.tokens);
    let ranges: Vec<Range<usize>> = valid.iter().map(|(_, t)| t.range.clone()).collect();
    markdown::to_html_with(&draft.text, &ranges, &allow_link, &mut |index, out| {
        if let Some((_, token)) = valid.get(index) {
            out.push_str(&token_html(token, &draft.text[token.range.clone()]));
        }
    })
}

const DEFAULT_MAX_ROWS: usize = 8;
const TEXT_SIZE_REMS: f32 = 0.875;
const LINE_HEIGHT_REMS: f32 = 1.25;
const SYNTAX_FADE: f32 = 0.45;
const VERTICAL_PADDING: f32 = 8.;

/// The kind of edit the editor is about to make, known from the action that
/// asked for it. Edits with no action (typing, paste, IME) are typing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Typing,
    Deletion,
    /// Undo or redo, whose caret says nothing about where the text changed.
    Replay,
    /// Indenting or outdenting, which edits the line start, away from the caret.
    Away,
}

/// What a [`Composer`] reports to its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerEvent {
    /// Enter outside an open code block, or Cmd+Enter anywhere: send the message.
    Submit,
    /// The text changed.
    Change,
}

/// A multi-line Markdown compose box. Enter submits, Shift+Enter adds a line,
/// and Enter inside an unclosed code fence adds a line too. Cmd+Enter (Ctrl+Enter
/// elsewhere) always submits.
pub struct Composer {
    editor: Entity<EditorState>,
    styles: TextDecorationCollection,
    blocks: RangeDecorationCollection,
    tokens: Vec<Token>,
    /// The text the token ranges were last moved for.
    tokens_text: String,
    /// What the editor is about to do, from the action that asked for it,
    /// until the change it makes has been seen.
    pending: Pending,
    max_rows: usize,
    rows: usize,
    revision: u64,
    rows_measured_for: Option<(u64, Pixels, Pixels)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for Composer {}

impl Composer {
    /// A new, empty composer showing `placeholder` until something is typed.
    pub fn new(
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(false)
                .folding(false)
                .auto_close(false)
                .smart_indent(false)
                .soft_wrap(true)
                .searchable(false)
                .submit_on_enter(true)
                .placeholder(placeholder)
        });
        let (styles, blocks) = editor.update(cx, |state, cx| {
            (
                state.create_decorations_collection(Vec::new(), cx),
                state.create_range_decorations_collection(Vec::new(), cx),
            )
        });
        let subscriptions = vec![
            cx.subscribe_in(&editor, window, Self::on_input),
            cx.observe(&editor, |_, _, cx| cx.notify()),
        ];
        Self {
            editor,
            styles,
            blocks,
            tokens: Vec::new(),
            tokens_text: String::new(),
            pending: Pending::Typing,
            max_rows: DEFAULT_MAX_ROWS,
            rows: 1,
            revision: 0,
            rows_measured_for: None,
            _subscriptions: subscriptions,
        }
    }

    /// The most lines the box grows to before it scrolls. Defaults to 8.
    pub fn max_rows(mut self, rows: usize) -> Self {
        self.max_rows = rows.max(1);
        self
    }

    /// A number that changes whenever the text does, to tell cheaply whether
    /// [`Self::markdown`] needs reading again.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The Markdown source as typed.
    pub fn markdown(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    /// Replaces the text, clearing undo history and tokens. Emits no
    /// [`ComposerEvent::Change`].
    pub fn set_markdown(
        &mut self,
        text: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text: SharedString = text.into();
        self.set_draft(Draft::new(text.to_string()), window, cx);
    }

    /// The source with the tokens in it.
    pub fn draft(&self, cx: &App) -> Draft {
        Draft {
            text: self.markdown(cx),
            tokens: self.tokens.clone(),
        }
    }

    /// Replaces the text and tokens, clearing undo history. Tokens that don't
    /// fit the text are dropped. Emits no [`ComposerEvent::Change`].
    pub fn set_draft(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        let end = draft.text.len();
        self.tokens = tokens::valid(&draft.text, &draft.tokens)
            .into_iter()
            .map(|(_, token)| token.clone())
            .collect();
        self.tokens_text.clone_from(&draft.text);
        self.editor.update(cx, |state, cx| {
            state.set_value(draft.text, window, cx);
            state.set_selected_range(end..end, cx);
        });
        self.revision += 1;
        self.restyle(cx);
        cx.notify();
    }

    /// Replaces the byte range `range` with `text` kept whole as a [`Token`]
    /// carrying `key`, and puts the caret after it. Line breaks in `text`
    /// become spaces. Does nothing for an empty `text` or a range that isn't
    /// in the source.
    pub fn insert_token(
        &mut self,
        range: Range<usize>,
        text: &str,
        key: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_tokens(window, cx);
        let text: String = text
            .chars()
            .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c })
            .collect();
        if text.is_empty() || self.tokens_text.get(range.clone()).is_none() {
            return;
        }
        let token = range.start..range.start + text.len();
        self.editor.update(cx, |state, cx| {
            state.set_selected_range(range.clone(), cx);
            state.replace(text, window, cx);
        });
        tokens::apply(
            &mut self.tokens,
            tokens::Edit {
                start: range.start,
                old_end: range.end,
                new_end: token.end,
            },
            tokens::Touch::KeepText,
        );
        self.tokens_text = self.markdown(cx);
        let at = self.tokens.partition_point(|t| t.range.start < token.start);
        self.tokens.insert(
            at,
            Token {
                range: token,
                key: key.into(),
            },
        );
        self.restyle(cx);
        cx.notify();
    }

    /// Moves the tokens for whatever the editor changed since they were last
    /// moved. A token the change cuts into turns into text, except that a
    /// delete action takes the rest of the token with it.
    fn sync_tokens(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, cursor) = {
            let state = self.editor.read(cx);
            (state.value().to_string(), state.cursor())
        };
        if self.tokens.is_empty() {
            self.tokens_text = text;
            return;
        }
        if matches!(self.pending, Pending::Away | Pending::Replay)
            && let Some(moved) = tokens::reindented(&self.tokens_text, &text, &self.tokens)
        {
            self.tokens = moved;
            self.tokens_text = text;
            return;
        }
        let (edit, touch) = match self.pending {
            Pending::Replay | Pending::Away => (
                tokens::history_edit_between(&self.tokens_text, &text, &self.tokens),
                tokens::Touch::KeepText,
            ),
            Pending::Deletion => (
                tokens::edit_between(&self.tokens_text, &text, cursor),
                tokens::Touch::DeleteRest,
            ),
            Pending::Typing => (
                tokens::edit_between(&self.tokens_text, &text, cursor),
                tokens::Touch::KeepText,
            ),
        };
        let Some(edit) = edit else {
            return;
        };
        self.tokens_text = text;
        for leftover in tokens::apply(&mut self.tokens, edit, touch) {
            self.delete_tracked(leftover, window, cx);
        }
    }

    /// Backspace at the end of a token, or Delete at its start, removes the
    /// whole token as one edit, so one undo brings all of it back.
    fn delete_whole_token(
        &mut self,
        backward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_tokens(window, cx);
        let selected = self.editor.read(cx).selected_range();
        if !selected.is_empty() {
            return false;
        }
        let at = selected.start;
        let Some(range) = self
            .tokens
            .iter()
            .map(|t| t.range.clone())
            .find(|t| if backward { t.end == at } else { t.start == at })
        else {
            return false;
        };
        self.editor.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
            state.replace("", window, cx);
        });
        true
    }

    /// Notes what the edit an action is about to make is. The editor reports
    /// the edit in an event after the action, and the note is dropped one
    /// effect cycle after that, so an action that changes nothing can't
    /// leak into the next keystroke.
    fn note_pending(&mut self, pending: Pending, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = pending;
        cx.defer_in(window, |_, window, cx| {
            cx.defer_in(window, |this, _, _| this.pending = Pending::Typing);
        });
    }

    fn delete_tracked(&mut self, range: Range<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| {
            state.set_selected_range(range.clone(), cx);
            state.replace("", window, cx);
        });
        tokens::apply(
            &mut self.tokens,
            tokens::Edit {
                start: range.start,
                old_end: range.end,
                new_end: range.start,
            },
            tokens::Touch::KeepText,
        );
        self.tokens_text = self.markdown(cx);
    }

    /// Moves keyboard focus into the composer.
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.editor.update(cx, |state, cx| state.focus(window, cx));
    }

    /// The caret as a byte offset into [`Self::markdown`].
    pub fn cursor(&self, cx: &App) -> usize {
        self.editor.read(cx).cursor()
    }

    /// Types `text` at the caret, as one undo step.
    pub fn insert(
        &mut self,
        text: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        self.editor
            .update(cx, |state, cx| state.insert(text, window, cx));
    }

    /// Replaces the byte range `range` of the source with `text` and puts the
    /// caret after it, as one undo step.
    pub fn replace_range(
        &mut self,
        range: std::ops::Range<usize>,
        text: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        self.editor.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
            state.replace(text, window, cx);
        });
    }

    fn on_input(
        &mut self,
        _: &Entity<EditorState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter {
                secondary: true, ..
            } => cx.emit(ComposerEvent::Submit),
            InputEvent::PressEnter { shift: false, .. } => {
                if self.in_open_code_block(cx) {
                    let line_break = format!("\n{}", self.indent_at_cursor(cx));
                    self.editor
                        .update(cx, |state, cx| state.insert(line_break, window, cx));
                } else {
                    cx.emit(ComposerEvent::Submit);
                }
            }
            InputEvent::Change => {
                self.sync_tokens(window, cx);
                self.revision += 1;
                self.restyle(cx);
                cx.notify();
                cx.emit(ComposerEvent::Change);
            }
            InputEvent::Focus | InputEvent::Blur => cx.notify(),
            InputEvent::PressEnter { .. } => {}
        }
    }

    fn indent_at_cursor(&self, cx: &App) -> String {
        let state = self.editor.read(cx);
        let text = state.value();
        let cursor = state.cursor().min(text.len());
        let line_start = text[..cursor].rfind('\n').map_or(0, |at| at + 1);
        text[line_start..cursor]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect()
    }

    fn in_open_code_block(&self, cx: &App) -> bool {
        let state = self.editor.read(cx);
        let text = state.value();
        let cursor = state.cursor().min(text.len());
        text.is_char_boundary(cursor)
            && matches!(
                markdown::blocks(&markdown::masked(&text, &self.token_ranges())[..cursor]).last(),
                Some(markdown::Block::Code { close: None, .. })
            )
    }

    fn token_ranges(&self) -> Vec<Range<usize>> {
        self.tokens.iter().map(|t| t.range.clone()).collect()
    }

    fn restyle(&mut self, cx: &mut Context<Self>) {
        let text = self.markdown(cx);
        let token_ranges = self.token_ranges();
        let theme = cx.theme();
        let syntax = theme.muted_foreground;
        let link = theme.link;
        let code_background = theme.muted;
        let mut styles = Vec::new();
        let mut blocks = Vec::new();
        for (range, mark) in markdown::marks(&text, &token_ranges) {
            let style = match mark {
                markdown::Mark::Syntax => HighlightStyle {
                    color: Some(syntax),
                    fade_out: Some(SYNTAX_FADE),
                    ..HighlightStyle::default()
                },
                markdown::Mark::Strong => HighlightStyle {
                    font_weight: Some(FontWeight::BOLD),
                    ..HighlightStyle::default()
                },
                markdown::Mark::Italic => HighlightStyle {
                    font_style: Some(FontStyle::Italic),
                    ..HighlightStyle::default()
                },
                markdown::Mark::Strike => HighlightStyle {
                    strikethrough: Some(StrikethroughStyle {
                        thickness: px(1.),
                        color: None,
                    }),
                    ..HighlightStyle::default()
                },
                markdown::Mark::Code => HighlightStyle {
                    background_color: Some(code_background),
                    ..HighlightStyle::default()
                },
                markdown::Mark::Link => HighlightStyle {
                    color: Some(link),
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(link),
                        wavy: false,
                    }),
                    ..HighlightStyle::default()
                },
                markdown::Mark::Token => HighlightStyle {
                    color: Some(link),
                    font_weight: Some(FontWeight::SEMIBOLD),
                    ..HighlightStyle::default()
                },
                markdown::Mark::CodeBlock => {
                    blocks.push(
                        RangeDecoration::new(range)
                            .with_style(RangeDecorationStyle::Fill)
                            .with_color(code_background),
                    );
                    continue;
                }
            };
            styles.push(TextDecoration::new(range, style));
        }
        self.styles.set(styles, cx);
        self.blocks.set(blocks, cx);
    }

    fn wrapped_rows(&self, window: &Window, cx: &App) -> usize {
        let state = self.editor.read(cx);
        let text = state.value();
        let hard_lines = text.split('\n').count();
        let Some(width) = state
            .text_bounds()
            .map(|b| b.size.width)
            .filter(|w| *w > px(0.))
        else {
            return hard_lines.clamp(1, self.max_rows);
        };
        if text.is_empty() {
            return 1;
        }
        let run = TextRun {
            len: text.len(),
            font: font(cx.theme().font_family.clone()),
            color: cx.theme().foreground,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let font_size = rems(TEXT_SIZE_REMS).to_pixels(window.rem_size());
        let rows = match window
            .text_system()
            .shape_text(text, font_size, &[run], Some(width), None)
        {
            Ok(lines) => lines
                .iter()
                .map(|line| line.wrap_boundaries().len() + 1)
                .sum(),
            Err(_) => hard_lines,
        };
        rows.clamp(1, self.max_rows)
    }

    fn height(&self, window: &Window) -> Pixels {
        let line_height = rems(LINE_HEIGHT_REMS).to_pixels(window.rem_size());
        line_height * self.rows as f32 + px(VERTICAL_PADDING * 2.)
    }
}

impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.read(cx).focus_handle(cx)
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = self
            .editor
            .read(cx)
            .text_bounds()
            .map_or(px(0.), |b| b.size.width);
        let measured_for = Some((self.revision, width, window.rem_size()));
        if self.rows_measured_for != measured_for {
            self.rows = self.wrapped_rows(window, cx);
            self.rows_measured_for = measured_for;
        }
        let theme = cx.theme();
        let focused = self.editor.read(cx).focus_handle(cx).is_focused(window);
        div()
            .w_full()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.input)
            .bg(theme.input_background())
            .when(focused, |frame| frame.focus_ring_style(window, cx))
            .capture_action(cx.listener(|this, _: &Undo, window, cx| {
                this.note_pending(Pending::Replay, window, cx)
            }))
            .capture_action(cx.listener(|this, _: &Redo, window, cx| {
                this.note_pending(Pending::Replay, window, cx)
            }))
            .capture_action(cx.listener(|this, _: &Backspace, window, cx| {
                if this.delete_whole_token(true, window, cx) {
                    cx.stop_propagation();
                } else {
                    this.note_pending(Pending::Deletion, window, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &Delete, window, cx| {
                if this.delete_whole_token(false, window, cx) {
                    cx.stop_propagation();
                } else {
                    this.note_pending(Pending::Deletion, window, cx);
                }
            }))
            .capture_action(
                cx.listener(|this, _: &DeleteToPreviousWordStart, window, cx| {
                    this.note_pending(Pending::Deletion, window, cx)
                }),
            )
            .capture_action(cx.listener(|this, _: &DeleteToNextWordEnd, window, cx| {
                this.note_pending(Pending::Deletion, window, cx)
            }))
            .capture_action(
                cx.listener(|this, _: &DeleteToBeginningOfLine, window, cx| {
                    this.note_pending(Pending::Deletion, window, cx)
                }),
            )
            .capture_action(cx.listener(|this, _: &DeleteToEndOfLine, window, cx| {
                this.note_pending(Pending::Deletion, window, cx)
            }))
            .capture_action(cx.listener(|this, _: &Cut, window, cx| {
                this.note_pending(Pending::Deletion, window, cx)
            }))
            .capture_action(cx.listener(|this, _: &Indent, window, cx| {
                this.note_pending(Pending::Away, window, cx)
            }))
            .capture_action(cx.listener(|this, _: &Outdent, window, cx| {
                this.note_pending(Pending::Away, window, cx)
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                this.note_pending(Pending::Away, window, cx)
            }))
            .capture_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                this.note_pending(Pending::Away, window, cx)
            }))
            .child(
                Editor::new(&self.editor)
                    .appearance(false)
                    .h(self.height(window))
                    .font_family(theme.font_family.clone())
                    .text_size(rems(TEXT_SIZE_REMS))
                    .line_height(rems(LINE_HEIGHT_REMS)),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use std::ops::Range;

    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
        Subscription, TestAppContext, VisualTestContext, Window, div,
    };

    use gpui_kit::component::input::{Enter, IndentInline, Outdent};

    use super::{Composer, ComposerEvent, DEFAULT_MAX_ROWS, Draft, Token};

    struct Harness {
        composer: Entity<Composer>,
        events: Rc<RefCell<Vec<ComposerEvent>>>,
        _subscription: Subscription,
    }

    impl Render for Harness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.composer.clone())
        }
    }

    fn open(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Composer>,
        Rc<RefCell<Vec<ComposerEvent>>>,
        &mut VisualTestContext,
    ) {
        cx.update(gpui_kit::init);
        let events = Rc::new(RefCell::new(Vec::new()));
        let seen = events.clone();
        let (harness, cx) = cx.add_window_view(|window, cx| {
            let composer = cx.new(|cx| Composer::new("Message", window, cx));
            let subscription = cx.subscribe(&composer, move |_, _, event, _| {
                seen.borrow_mut().push(*event);
            });
            Harness {
                composer,
                events: events.clone(),
                _subscription: subscription,
            }
        });
        let composer = cx.read(|cx| harness.read(cx).composer.clone());
        let events = cx.read(|cx| harness.read(cx).events.clone());
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| composer.focus(window, cx));
            window.draw(cx).clear(cx);
        });
        (composer, events, cx)
    }

    fn text(composer: &Entity<Composer>, cx: &mut VisualTestContext) -> String {
        cx.read(|cx| composer.read(cx).markdown(cx))
    }

    #[gpui_kit::test]
    fn enter_submits_and_keeps_the_text(cx: &mut TestAppContext) {
        let (composer, events, cx) = open(cx);
        cx.simulate_input("**hi**");
        cx.dispatch_action(Enter {
            secondary: false,
            shift: false,
        });
        assert_eq!(text(&composer, cx), "**hi**");
        assert_eq!(events.borrow().last(), Some(&ComposerEvent::Submit));
    }

    #[gpui_kit::test]
    fn shift_enter_adds_a_line(cx: &mut TestAppContext) {
        let (composer, events, cx) = open(cx);
        cx.simulate_input("a");
        cx.dispatch_action(Enter {
            secondary: false,
            shift: true,
        });
        cx.simulate_input("b");
        assert_eq!(text(&composer, cx), "a\nb");
        assert!(!events.borrow().contains(&ComposerEvent::Submit));
    }

    #[gpui_kit::test]
    fn enter_inside_an_open_code_fence_adds_a_line(cx: &mut TestAppContext) {
        let (composer, events, cx) = open(cx);
        cx.simulate_input("```");
        cx.dispatch_action(Enter {
            secondary: false,
            shift: false,
        });
        cx.simulate_input("x");
        assert_eq!(text(&composer, cx), "```\nx");
        assert!(!events.borrow().contains(&ComposerEvent::Submit));
        cx.dispatch_action(Enter {
            secondary: false,
            shift: false,
        });
        cx.simulate_input("```");
        cx.dispatch_action(Enter {
            secondary: false,
            shift: false,
        });
        assert_eq!(text(&composer, cx), "```\nx\n```");
        assert_eq!(events.borrow().last(), Some(&ComposerEvent::Submit));
    }

    #[gpui_kit::test]
    fn enter_inside_a_fence_keeps_the_line_indent(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("```");
        cx.dispatch_action(Enter {
            secondary: false,
            shift: false,
        });
        cx.simulate_input("  if x {");
        cx.dispatch_action(Enter {
            secondary: false,
            shift: false,
        });
        assert_eq!(text(&composer, cx), "```\n  if x {\n  ");
    }

    #[gpui_kit::test]
    fn cmd_enter_submits_inside_an_open_code_fence(cx: &mut TestAppContext) {
        let (composer, events, cx) = open(cx);
        cx.simulate_input("```");
        cx.dispatch_action(Enter {
            secondary: true,
            shift: false,
        });
        assert_eq!(text(&composer, cx), "```");
        assert_eq!(events.borrow().last(), Some(&ComposerEvent::Submit));
    }

    #[gpui_kit::test]
    fn set_markdown_replaces_the_text(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("old");
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| {
                composer.set_markdown("_new_", window, cx)
            });
        });
        cx.simulate_input("!");
        assert_eq!(text(&composer, cx), "_new_!");
    }

    fn put_mention(composer: &Entity<Composer>, cx: &mut VisualTestContext) {
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| {
                let at = composer.cursor(cx);
                composer.insert_token(at..at, "@Maja Holm", "maja", window, cx);
            });
        });
        cx.run_until_parked();
    }

    fn mentions(composer: &Entity<Composer>, cx: &mut VisualTestContext) -> Vec<String> {
        cx.read(|cx| {
            let draft = composer.read(cx).draft(cx);
            draft
                .tokens
                .iter()
                .filter_map(|t| draft.token_text(t).map(|text| format!("{}={text}", t.key)))
                .collect()
        })
    }

    #[gpui_kit::test]
    fn a_token_replaces_the_typed_query(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi @ma");
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| {
                composer.insert_token(3..6, "@Maja\nHolm", "maja", window, cx);
            });
        });
        cx.simulate_input("!");
        assert_eq!(text(&composer, cx), "hi @Maja Holm!");
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
    }

    #[gpui_kit::test]
    fn backspace_removes_a_whole_mention(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi ");
        put_mention(&composer, cx);
        cx.simulate_input(" ");
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi ");
        assert!(mentions(&composer, cx).is_empty());
        cx.simulate_input("ok");
        assert_eq!(text(&composer, cx), "hi ok");
    }

    #[gpui_kit::test]
    fn delete_from_before_removes_a_whole_mention(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        put_mention(&composer, cx);
        cx.simulate_input(" x");
        cx.simulate_keystrokes("cmd-left delete");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), " x");
        assert!(mentions(&composer, cx).is_empty());
    }

    #[gpui_kit::test]
    fn editing_around_a_mention_keeps_it(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("to ");
        put_mention(&composer, cx);
        cx.simulate_input(" and **you**");
        cx.simulate_keystrokes("cmd-left");
        cx.simulate_input("Hey ");
        cx.simulate_keystrokes("cmd-right backspace backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "Hey to @Maja Holm and **you");
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
    }

    #[gpui_kit::test]
    fn typing_inside_a_mention_makes_it_text(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        put_mention(&composer, cx);
        cx.simulate_keystrokes("left left");
        cx.simulate_input("x");
        assert_eq!(text(&composer, cx), "@Maja Hoxlm");
        assert!(mentions(&composer, cx).is_empty());
    }

    #[gpui_kit::test]
    fn undo_after_insert_token_restores_the_typed_query(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi @Ma");
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| {
                composer.insert_token(3..6, "@Maja Holm", "maja", window, cx);
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi @Ma");
        assert!(mentions(&composer, cx).is_empty());
        cx.simulate_keystrokes("cmd-shift-z");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi @Maja Holm");
        cx.simulate_input("!");
        assert_eq!(text(&composer, cx), "hi @Maja Holm!");
    }

    #[gpui_kit::test]
    fn undoing_a_delete_next_to_a_mention_keeps_it(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        put_mention(&composer, cx);
        cx.simulate_input("m");
        cx.simulate_keystrokes("left delete");
        cx.run_until_parked();
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "@Maja Holmm");
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "m");
    }

    #[gpui_kit::test]
    fn a_noop_undo_does_not_change_the_next_backspace(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| {
                composer.set_draft(
                    Draft {
                        text: "@Maja Holm".into(),
                        tokens: vec![Token {
                            range: 0..10,
                            key: "maja".into(),
                        }],
                    },
                    window,
                    cx,
                )
            });
        });
        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "");
    }

    #[gpui_kit::test]
    fn one_undo_brings_back_a_mention_backspace_removed(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi ");
        put_mention(&composer, cx);
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi ");
        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi @Maja Holm");
    }

    #[gpui_kit::test]
    fn outdenting_a_line_keeps_its_mention(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("  hi ");
        put_mention(&composer, cx);
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi @Maja Holm");
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
    }

    fn select(composer: &Entity<Composer>, range: Range<usize>, cx: &mut VisualTestContext) {
        VisualTestContext::update(cx, |_, cx| {
            composer.update(cx, |composer, cx| {
                composer
                    .editor
                    .update(cx, |state, cx| state.set_selected_range(range, cx));
            });
        });
    }

    #[gpui_kit::test]
    fn typing_over_a_selected_mention_replaces_it(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi ");
        put_mention(&composer, cx);
        select(&composer, 3..13, cx);
        cx.simulate_input("@");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi @");
        assert!(mentions(&composer, cx).is_empty());
    }

    #[gpui_kit::test]
    fn typing_over_part_of_a_mention_keeps_the_rest_as_text(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi ");
        put_mention(&composer, cx);
        select(&composer, 4..8, cx);
        cx.simulate_input("a");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi @a Holm");
        assert!(mentions(&composer, cx).is_empty());
    }

    #[gpui_kit::test]
    fn deleting_a_selection_inside_a_mention_removes_all_of_it(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi ");
        put_mention(&composer, cx);
        cx.simulate_input(" x");
        select(&composer, 4..8, cx);
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi  x");
    }

    #[gpui_kit::test]
    fn backspace_and_delete_take_one_of_two_adjacent_mentions(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        put_mention(&composer, cx);
        put_mention(&composer, cx);
        cx.simulate_input(" x");
        assert_eq!(mentions(&composer, cx).len(), 2);
        cx.simulate_keystrokes("left left backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "@Maja Holm x");
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
        cx.simulate_input("y");
        cx.simulate_keystrokes("cmd-left delete");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "y x");
        assert!(mentions(&composer, cx).is_empty());
    }

    fn two_lines_of_mentions<'a>(
        indent: &str,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Composer>, &'a mut VisualTestContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input(indent);
        put_mention(&composer, cx);
        cx.simulate_input(" hi");
        cx.simulate_keystrokes("shift-enter");
        cx.simulate_input(indent);
        put_mention(&composer, cx);
        cx.simulate_input(" yo");
        assert_eq!(mentions(&composer, cx).len(), 2);
        let len = text(&composer, cx).len();
        select(&composer, 0..len, cx);
        (composer, cx)
    }

    #[gpui_kit::test]
    fn indenting_several_lines_keeps_every_mention(cx: &mut TestAppContext) {
        let (composer, cx) = two_lines_of_mentions("", cx);
        cx.dispatch_action(IndentInline);
        cx.run_until_parked();
        assert_ne!(text(&composer, cx), "@Maja Holm hi\n@Maja Holm yo");
        assert_eq!(
            mentions(&composer, cx),
            ["maja=@Maja Holm", "maja=@Maja Holm"]
        );
    }

    #[gpui_kit::test]
    fn undoing_and_redoing_a_block_indent_keeps_every_mention(cx: &mut TestAppContext) {
        let (composer, cx) = two_lines_of_mentions("", cx);
        cx.dispatch_action(IndentInline);
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "@Maja Holm hi\n@Maja Holm yo");
        assert_eq!(
            mentions(&composer, cx),
            ["maja=@Maja Holm", "maja=@Maja Holm"]
        );
        cx.simulate_keystrokes("cmd-shift-z");
        cx.run_until_parked();
        assert_ne!(text(&composer, cx), "@Maja Holm hi\n@Maja Holm yo");
        assert_eq!(
            mentions(&composer, cx),
            ["maja=@Maja Holm", "maja=@Maja Holm"]
        );
    }

    #[gpui_kit::test]
    fn undoing_typed_leading_spaces_keeps_the_mention(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi ");
        put_mention(&composer, cx);
        cx.simulate_input(" x");
        cx.simulate_keystrokes("cmd-left");
        cx.simulate_input("   ");
        cx.run_until_parked();
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi @Maja Holm x");
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
        cx.simulate_keystrokes("cmd-shift-z");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "   hi @Maja Holm x");
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
    }

    #[gpui_kit::test]
    fn outdenting_several_lines_keeps_every_mention(cx: &mut TestAppContext) {
        let (composer, cx) = two_lines_of_mentions("    ", cx);
        cx.dispatch_action(Outdent);
        cx.run_until_parked();
        assert_ne!(text(&composer, cx), "    @Maja Holm hi\n    @Maja Holm yo");
        assert_eq!(
            mentions(&composer, cx),
            ["maja=@Maja Holm", "maja=@Maja Holm"]
        );
    }

    #[gpui_kit::test]
    fn cut_inside_a_mention_removes_all_of_it(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        put_mention(&composer, cx);
        cx.simulate_input(" x");
        select(&composer, 1..5, cx);
        cx.simulate_keystrokes("cmd-x");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), " x");
    }

    #[gpui_kit::test]
    fn deleting_a_word_inside_a_mention_removes_all_of_it(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi ");
        put_mention(&composer, cx);
        cx.simulate_input(" x");
        cx.simulate_keystrokes("left left left left left left");
        cx.simulate_keystrokes("alt-backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), "hi  x");
    }

    #[gpui_kit::test]
    fn deleting_to_the_line_start_inside_a_mention_removes_all_of_it(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        put_mention(&composer, cx);
        cx.simulate_input(" x");
        cx.simulate_keystrokes("left left left left left");
        cx.simulate_keystrokes("cmd-backspace");
        cx.run_until_parked();
        assert_eq!(text(&composer, cx), " x");
    }

    #[gpui_kit::test]
    fn a_draft_keeps_its_mentions(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        cx.simulate_input("hi ");
        put_mention(&composer, cx);
        let draft = cx.read(|cx| composer.read(cx).draft(cx));
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| composer.set_markdown("", window, cx));
        });
        assert!(mentions(&composer, cx).is_empty());
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| composer.set_draft(draft, window, cx));
        });
        assert_eq!(mentions(&composer, cx), ["maja=@Maja Holm"]);
    }

    #[gpui_kit::test]
    fn the_box_grows_with_its_lines_up_to_the_limit(cx: &mut TestAppContext) {
        let (composer, _, cx) = open(cx);
        let rows = |cx: &mut VisualTestContext| cx.read(|cx| composer.read(cx).rows);
        assert_eq!(rows(cx), 1);
        VisualTestContext::update(cx, |window, cx| {
            composer.update(cx, |composer, cx| {
                composer.set_markdown("1\n2\n3", window, cx)
            });
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
        VisualTestContext::update(cx, |window, cx| window.draw(cx).clear(cx));
        assert_eq!(rows(cx), 3);
        VisualTestContext::update(cx, |window, cx| {
            let long = (0..20)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            composer.update(cx, |composer, cx| composer.set_markdown(long, window, cx));
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
        assert_eq!(rows(cx), DEFAULT_MAX_ROWS);
    }
}
