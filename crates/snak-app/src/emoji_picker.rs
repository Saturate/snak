//! The searchable emoji picker, shared by the composer and reactions.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, h_flex,
    input::{Escape, Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::emoji::{self, Emoji};

const COLUMNS: usize = 9;
const CELL: f32 = 32.;
const SEARCH_LIMIT: usize = COLUMNS * 8;
const LIST_HEIGHT: f32 = CELL * 8.;
const GRID_WIDTH: f32 = CELL * COLUMNS as f32;
const GROUP_COMPONENTS: &str = "components";

pub enum PickerEvent {
    Picked(&'static Emoji),
    Dismissed,
}

enum Row {
    Group(SharedString),
    Emoji(Vec<&'static Emoji>),
}

pub struct EmojiPicker {
    search: Entity<InputState>,
    rows: Rc<Vec<Row>>,
    first: Option<&'static Emoji>,
    scroll: UniformListScrollHandle,
    _subscription: Subscription,
}

impl EventEmitter<PickerEvent> for EmojiPicker {}

impl Focusable for EmojiPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
}

impl EmojiPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search emoji"));
        let subscription =
            cx.subscribe_in(&search, window, |this, _, event, window, cx| match event {
                InputEvent::Change => this.update_rows(cx),
                InputEvent::PressEnter { .. } => {
                    if let Some(first) = this.first {
                        this.pick(first, window, cx);
                    }
                }
                _ => {}
            });
        let mut this = Self {
            search,
            rows: Rc::default(),
            first: None,
            scroll: UniformListScrollHandle::new(),
            _subscription: subscription,
        };
        this.update_rows(cx);
        this
    }

    fn update_rows(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().to_string();
        let mut rows = Vec::new();
        if query.trim().is_empty() {
            let catalog = emoji::catalog();
            for (group, name) in catalog.groups.iter().enumerate() {
                if name == GROUP_COMPONENTS {
                    continue;
                }
                let members: Vec<&'static Emoji> =
                    catalog.emoji.iter().filter(|e| e.group == group).collect();
                if members.is_empty() {
                    continue;
                }
                rows.push(Row::Group(capitalize(name).into()));
                rows.extend(members.chunks(COLUMNS).map(|c| Row::Emoji(c.to_vec())));
            }
            self.first = None;
        } else {
            let found = emoji::search(&query, SEARCH_LIMIT);
            self.first = found.first().copied();
            rows.extend(found.chunks(COLUMNS).map(|c| Row::Emoji(c.to_vec())));
        }
        self.rows = Rc::new(rows);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn pick(&mut self, emoji: &'static Emoji, window: &mut Window, cx: &mut Context<Self>) {
        self.search
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.update_rows(cx);
        cx.emit(PickerEvent::Picked(emoji));
    }

    fn dismiss(&mut self, _: &Escape, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(PickerEvent::Dismissed);
    }
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

impl Render for EmojiPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let rows = self.rows.clone();
        let view = cx.entity().downgrade();
        let (hover, muted) = (theme.muted, theme.muted_foreground);
        let empty = rows.is_empty();
        v_flex()
            .id("emoji-picker")
            .w(px(GRID_WIDTH))
            .gap_2()
            .capture_action(cx.listener(Self::dismiss))
            .child(Input::new(&self.search).small())
            .when(empty, |el| {
                el.child(
                    div()
                        .h(px(LIST_HEIGHT))
                        .text_sm()
                        .text_color(muted)
                        .child("No emoji found"),
                )
            })
            .when(!empty, |el| {
                el.child(
                    uniform_list("emoji-rows", rows.len(), move |range, _, _| {
                        range
                            .map(|i| match &rows[i] {
                                Row::Group(name) => div()
                                    .h(px(CELL))
                                    .flex()
                                    .items_end()
                                    .pb_1()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(name.clone())
                                    .into_any_element(),
                                Row::Emoji(cells) => h_flex()
                                    .h(px(CELL))
                                    .children(cells.iter().enumerate().map(|(j, &e)| {
                                        let view = view.clone();
                                        div()
                                            .id(("emoji", i * COLUMNS + j))
                                            .size(px(CELL))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded_md()
                                            .text_xl()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(hover))
                                            .tooltip(move |window, cx| {
                                                gpui_kit::component::tooltip::Tooltip::new(format!(
                                                    ":{}:",
                                                    e.shortcode()
                                                ))
                                                .build(window, cx)
                                            })
                                            .on_click(move |_, window, cx| {
                                                view.update(cx, |this, cx| {
                                                    this.pick(e, window, cx)
                                                })
                                                .ok();
                                            })
                                            .child(e.glyph.clone())
                                    }))
                                    .into_any_element(),
                            })
                            .collect()
                    })
                    .track_scroll(&self.scroll)
                    .flex_none()
                    .w(px(GRID_WIDTH))
                    .h(px(LIST_HEIGHT)),
                )
            })
    }
}
