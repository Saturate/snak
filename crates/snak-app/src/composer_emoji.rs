//! Emoji for a composer: `:shortcode` suggestions above it, `:code:` turned
//! into its emoji as the closing colon is typed, and a button with the picker.
//!
//! Built on the composer's caret and range edits; the keys the list takes are
//! captured before they reach the composer.

use std::ops::Range;

use gpui_kit::component::{
    ActiveTheme as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Enter, Escape, IndentInline, MoveDown, MoveUp},
    popover::Popover,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use snak_composer::{Composer, ComposerEvent};

use crate::emoji::{self, Emoji, SUGGESTION_LIMIT};
use crate::emoji_picker::{EmojiPicker, PickerEvent};

const POPUP_WIDTH: f32 = 280.;
/// Raises the button off the composer's bottom edge so the two share a centre
/// on a one-line composer: the field is this much taller per side.
const BUTTON_LIFT: f32 = 3.;

struct Suggestions {
    range: Range<usize>,
    query: String,
    matches: Vec<&'static Emoji>,
    selected: usize,
}

pub struct ComposerEmoji {
    input: Entity<Composer>,
    picker: Entity<EmojiPicker>,
    picker_open: bool,
    seen: (String, usize),
    seen_at: Option<(u64, usize)>,
    suggestions: Option<Suggestions>,
    /// Where a shortcode starts that Escape closed, so it stays closed while
    /// that code is typed.
    dismissed: Option<usize>,
    _subscriptions: Vec<Subscription>,
}

impl ComposerEmoji {
    pub fn new(input: Entity<Composer>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let picker = cx.new(|cx| EmojiPicker::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, event, window, cx| {
                if let ComposerEvent::Change = event {
                    this.after_edit(window, cx);
                }
            }),
            cx.subscribe_in(&picker, window, |this, _, event, window, cx| {
                if let PickerEvent::Picked(emoji) = event {
                    this.input.update(cx, |composer, cx| {
                        composer.insert(emoji.glyph.clone(), window, cx)
                    });
                }
                this.picker_open = false;
                this.input
                    .update(cx, |composer, cx| composer.focus(window, cx));
                cx.notify();
            }),
            cx.observe(&input, |_, _, cx| cx.notify()),
        ];
        Self {
            input,
            picker,
            picker_open: false,
            seen: (String::new(), 0),
            seen_at: None,
            suggestions: None,
            dismissed: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn open_picker(&mut self) {
        self.picker_open = true;
    }

    fn after_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let composer = self.input.read(cx);
        let (text, cursor) = (composer.markdown(cx), composer.cursor(cx));
        if emoji::typed_char(&self.seen.0, &text, cursor) == Some(':')
            && let Some((range, found)) = emoji::closing_code(&text, cursor)
        {
            self.put(range, &found.glyph, window, cx);
        }
        self.refresh(cx);
    }

    fn put(
        &mut self,
        range: Range<usize>,
        glyph: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let glyph = glyph.to_string();
        self.input.update(cx, |composer, cx| {
            composer.replace_range(range, glyph, window, cx)
        });
    }

    /// Brings the suggestions in line with the text and cursor, which also
    /// change without an edit event (clicks, arrows, a cleared draft).
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let composer = self.input.read(cx);
        let at = (composer.revision(), composer.cursor(cx));
        if self.seen_at == Some(at) {
            return;
        }
        self.seen_at = Some(at);
        let now = (composer.markdown(cx), at.1);
        if now == self.seen {
            return;
        }
        let Some((range, query)) = emoji::active_query(&now.0, now.1) else {
            self.seen = now;
            self.suggestions = None;
            self.dismissed = None;
            return;
        };
        self.seen = now;
        if self.dismissed == Some(range.start) {
            self.suggestions = None;
            return;
        }
        self.dismissed = None;
        let matches = emoji::search(&query, SUGGESTION_LIMIT);
        self.suggestions = (!matches.is_empty()).then_some(Suggestions {
            range,
            query,
            matches,
            selected: 0,
        });
    }

    fn pick(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.suggestions.take() else {
            return;
        };
        let Some(found) = s.matches.get(index) else {
            return;
        };
        self.put(s.range, &format!("{} ", found.glyph), window, cx);
        self.refresh(cx);
        cx.notify();
    }

    /// Whether the suggestions take the keys now: only while they show,
    /// for the composer that has focus, and never under the open picker.
    fn listening(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        self.refresh(cx);
        self.suggestions.is_some() && !self.picker_open && self.input_focused(window, cx)
    }

    fn input_focused(&self, window: &Window, cx: &App) -> bool {
        self.input.read(cx).focus_handle(cx).is_focused(window)
    }

    fn move_selection(&mut self, by: isize, window: &Window, cx: &mut Context<Self>) -> bool {
        if !self.listening(window, cx) {
            return false;
        }
        let Some(s) = self.suggestions.as_mut() else {
            return false;
        };
        let len = s.matches.len() as isize;
        s.selected = (s.selected as isize + by).rem_euclid(len) as usize;
        cx.notify();
        true
    }

    fn on_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.move_selection(-1, window, cx) {
            cx.stop_propagation();
        }
    }

    fn on_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        if self.move_selection(1, window, cx) {
            cx.stop_propagation();
        }
    }

    fn on_enter(&mut self, action: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if action.shift || action.secondary {
            return;
        }
        self.accept(window, cx);
    }

    fn on_tab(&mut self, _: &IndentInline, window: &mut Window, cx: &mut Context<Self>) {
        self.accept(window, cx);
    }

    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.listening(window, cx) {
            return;
        }
        if let Some(selected) = self.suggestions.as_ref().map(|s| s.selected) {
            cx.stop_propagation();
            self.pick(selected, window, cx);
        }
    }

    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if !self.listening(window, cx) {
            return;
        }
        if let Some(s) = self.suggestions.take() {
            cx.stop_propagation();
            self.dismissed = Some(s.range.start);
            cx.notify();
        }
    }

    fn render_suggestions(&self, s: &Suggestions, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .id("emoji-suggestions")
            .absolute()
            .bottom_full()
            .left_0()
            .mb_1()
            .w(px(POPUP_WIDTH))
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .shadow_md()
            .occlude()
            .children(s.matches.iter().enumerate().map(|(i, found)| {
                h_flex()
                    .id(("emoji-suggestion", i))
                    .gap_2()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(i == s.selected, |el| el.bg(theme.accent))
                    .hover(|el| el.bg(theme.muted))
                    .on_click(cx.listener(move |this, _, window, cx| this.pick(i, window, cx)))
                    .child(div().text_lg().child(found.glyph.clone()))
                    .child(
                        div()
                            .text_sm()
                            .truncate()
                            .child(format!(":{}:", found.shortcode_for(&s.query))),
                    )
            }))
    }
}

impl Render for ComposerEmoji {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let showing = self.listening(window, cx);
        let picker = self.picker.clone();
        let picker_focus = picker.focus_handle(cx);
        let suggestions = self
            .suggestions
            .as_ref()
            .filter(|_| showing)
            .map(|s| self.render_suggestions(s, cx).into_any_element());
        div()
            .relative()
            .w_full()
            .capture_action(cx.listener(Self::on_up))
            .capture_action(cx.listener(Self::on_down))
            .capture_action(cx.listener(Self::on_enter))
            .capture_action(cx.listener(Self::on_tab))
            .capture_action(cx.listener(Self::on_escape))
            .child(
                h_flex()
                    .items_end()
                    .gap_1()
                    .child(div().flex_1().min_w_0().child(self.input.clone()))
                    .child(
                        div().mb(px(BUTTON_LIFT)).child(
                            Popover::new("emoji-picker")
                                .anchor(Anchor::BottomRight)
                                .open(self.picker_open)
                                .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                                    this.picker_open = *open;
                                    cx.notify();
                                }))
                                .track_focus(&picker_focus)
                                .trigger(
                                    Button::new("emoji-button")
                                        .ghost()
                                        .label("🙂")
                                        .tooltip("Emoji"),
                                )
                                .content(move |_, _, _| picker.clone()),
                        ),
                    ),
            )
            .when_some(suggestions, |el, popup| {
                el.child(deferred(popup).with_priority(1))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::ComposerEmoji;
    use gpui_kit::{AppContext as _, Entity, Focusable as _, TestAppContext, VisualTestContext};
    use snak_composer::Composer;

    fn composer(cx: &mut TestAppContext) -> (Entity<ComposerEmoji>, &mut VisualTestContext) {
        cx.update(gpui_kit::component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| Composer::new("Message", window, cx));
            ComposerEmoji::new(input, window, cx)
        });
        view.update_in(cx, |this, window, cx| {
            this.input
                .update(cx, |composer, cx| composer.focus(window, cx))
        });
        (view, cx)
    }

    fn text(view: &Entity<ComposerEmoji>, cx: &mut VisualTestContext) -> String {
        view.read_with(cx, |this, cx| this.input.read(cx).markdown(cx))
    }

    fn shown(view: &Entity<ComposerEmoji>, cx: &mut VisualTestContext) -> Vec<String> {
        view.read_with(cx, |this, _| {
            this.suggestions
                .as_ref()
                .map(|s| s.matches.iter().map(|e| e.glyph.clone()).collect())
                .unwrap_or_default()
        })
    }

    #[gpui_kit::test]
    fn typing_a_shortcode_suggests_and_enter_picks(cx: &mut TestAppContext) {
        let (view, cx) = composer(cx);
        cx.simulate_input("nice :thu");
        cx.run_until_parked();
        assert_eq!(shown(&view, cx).first().map(String::as_str), Some("👍"));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(text(&view, cx), "nice 👍 ");
        assert!(shown(&view, cx).is_empty());
    }

    #[gpui_kit::test]
    fn arrows_move_the_choice_and_tab_picks(cx: &mut TestAppContext) {
        let (view, cx) = composer(cx);
        cx.simulate_input(":thu");
        cx.run_until_parked();
        let second = shown(&view, cx)[1].clone();
        cx.simulate_keystrokes("down tab");
        cx.run_until_parked();
        assert_eq!(text(&view, cx), format!("{second} "));
    }

    #[gpui_kit::test]
    fn escape_closes_until_the_shortcode_ends(cx: &mut TestAppContext) {
        let (view, cx) = composer(cx);
        cx.simulate_input(":thu");
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.simulate_input("m");
        cx.run_until_parked();
        assert!(shown(&view, cx).is_empty());
        cx.simulate_input(" :smi");
        cx.run_until_parked();
        assert!(!shown(&view, cx).is_empty());
    }

    #[gpui_kit::test]
    fn keys_typed_in_the_open_picker_stay_in_the_picker(cx: &mut TestAppContext) {
        let (view, cx) = composer(cx);
        cx.simulate_input("nice :thu");
        cx.run_until_parked();
        view.update_in(cx, |this, window, cx| {
            this.open_picker();
            let picker = this.picker.focus_handle(cx);
            picker.focus(window, cx);
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_input("rock");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(text(&view, cx), "nice :thu🪨");
        assert!(view.read_with(cx, |this, _| !this.picker_open));
    }

    #[gpui_kit::test]
    fn suggestions_hide_while_the_composer_has_no_focus(cx: &mut TestAppContext) {
        let (view, cx) = composer(cx);
        cx.simulate_input(":thu");
        cx.run_until_parked();
        cx.update(|window, cx| window.blur(cx));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(text(&view, cx), ":thu");
    }

    #[gpui_kit::test]
    fn a_complete_shortcode_becomes_its_emoji(cx: &mut TestAppContext) {
        let (view, cx) = composer(cx);
        cx.simulate_input("ship it :rocket:");
        cx.run_until_parked();
        assert_eq!(text(&view, cx), "ship it 🚀");
    }

    #[gpui_kit::test]
    fn times_stay_as_typed(cx: &mut TestAppContext) {
        let (view, cx) = composer(cx);
        cx.simulate_input("at 10:30:");
        cx.run_until_parked();
        assert_eq!(text(&view, cx), "at 10:30:");
        assert!(shown(&view, cx).is_empty());
    }
}
