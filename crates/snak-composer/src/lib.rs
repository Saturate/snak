//! A compose box for GPUI that formats Markdown as you type.
//!
//! `**bold**`, `_italic_`, `~~strike~~`, `` `code` ``, fenced code blocks,
//! lists and links are styled in place while their characters stay in the
//! text, so what you see is what you edit. [`Composer::markdown`] returns the
//! source and [`to_html`] turns it into HTML when sending.

mod markdown;

use gpui_kit::component::{
    ActiveTheme as _, ThemeStyled as _,
    input::{
        Editor, EditorState, InputEvent, RangeDecoration, RangeDecorationCollection,
        RangeDecorationStyle, TextDecoration, TextDecorationCollection,
    },
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub use markdown::to_html;

const DEFAULT_MAX_ROWS: usize = 8;
const TEXT_SIZE_REMS: f32 = 0.875;
const LINE_HEIGHT_REMS: f32 = 1.25;
const SYNTAX_FADE: f32 = 0.45;
const VERTICAL_PADDING: f32 = 8.;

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

    /// Replaces the text, clearing undo history. Emits no [`ComposerEvent::Change`].
    pub fn set_markdown(
        &mut self,
        text: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        let end = text.len();
        self.editor.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            state.set_selected_range(end..end, cx);
        });
        self.revision += 1;
        self.restyle(cx);
        cx.notify();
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
                markdown::blocks(&text[..cursor]).last(),
                Some(markdown::Block::Code { close: None, .. })
            )
    }

    fn restyle(&mut self, cx: &mut Context<Self>) {
        let text = self.markdown(cx);
        let theme = cx.theme();
        let syntax = theme.muted_foreground;
        let link = theme.link;
        let code_background = theme.muted;
        let mut styles = Vec::new();
        let mut blocks = Vec::new();
        for (range, mark) in markdown::marks(&text) {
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

    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
        Subscription, TestAppContext, VisualTestContext, Window, div,
    };

    use gpui_kit::component::input::Enter;

    use super::{Composer, ComposerEvent, DEFAULT_MAX_ROWS};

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
