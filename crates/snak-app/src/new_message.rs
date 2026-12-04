//! "New message…": find someone in the directory and open the DM with them,
//! creating it when there is none yet.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _, WindowExt as _,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use snak_chat::{ChatBackend, ChatError, ConversationId, PersonMatch};

use crate::app::Snak;
use crate::io;

/// Typing pauses this long before the directory is asked, so each keystroke
/// doesn't send a request.
const SEARCH_DELAY: Duration = Duration::from_millis(250);

pub struct NewMessageDialog {
    input: Entity<InputState>,
    backend: Arc<dyn ChatBackend>,
    owner: WeakEntity<Snak>,
    results: Vec<PersonMatch>,
    searched: bool,
    opening: bool,
    error: Option<SharedString>,
    search: Option<Task<()>>,
    _subscription: Subscription,
}

impl NewMessageDialog {
    pub fn open(
        backend: Arc<dyn ChatBackend>,
        owner: WeakEntity<Snak>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let view = cx.new(|cx| Self::new(backend, owner, window, cx));
        let input = view.read(cx).input.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .title("New message")
                .w(px(480.))
                .content(move |content, _, _| content.child(view.clone()))
        });
        input.update(cx, |state, cx| state.focus(window, cx));
    }

    fn new(
        backend: Arc<dyn ChatBackend>,
        owner: WeakEntity<Snak>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Name or email"));
        let subscription =
            cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                InputEvent::Change => this.search(cx),
                InputEvent::PressEnter { .. } => {
                    if let Some(first) = this.results.first().cloned() {
                        this.pick(first, window, cx);
                    }
                }
                _ => {}
            });
        Self {
            input,
            backend,
            owner,
            results: Vec::new(),
            searched: false,
            opening: false,
            error: None,
            search: None,
            _subscription: subscription,
        }
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().trim().to_string();
        self.error = None;
        // Results for the previous text must not be what Enter picks.
        self.results.clear();
        // Quotes and backslashes are stripped from the directory query, so
        // text made only of them would search for nothing.
        if query.chars().all(|c| c == '"' || c == '\\') {
            self.results.clear();
            self.searched = false;
            self.search = None;
            cx.notify();
            return;
        }
        let backend = self.backend.clone();
        self.search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DELAY).await;
            let found = io(async move { backend.search_people(&query).await }).await;
            this.update(cx, |this, cx| {
                this.searched = true;
                match found {
                    Ok(people) => this.results = people,
                    Err(_) => {
                        tracing::warn!("people search failed");
                        this.results.clear();
                        this.error = Some("Search failed".into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn pick(&mut self, person: PersonMatch, window: &mut Window, cx: &mut Context<Self>) {
        if self.opening {
            return;
        }
        self.opening = true;
        self.error = None;
        cx.notify();
        let backend = self.backend.clone();
        let owner = self.owner.clone();
        cx.spawn_in(window, async move |this, cx| {
            let opened = io(async move { backend.open_direct_chat(&person.id).await }).await;
            match opened {
                // Navigates even when the dialog was closed while opening:
                // the chat exists on the service by now.
                Ok(id) => {
                    if this.upgrade().is_some() {
                        cx.update(|window, cx| window.close_dialog(cx)).ok();
                    }
                    owner
                        .update_in(cx, |snak, window, cx| snak.open_direct_chat(id, window, cx))
                        .ok();
                }
                Err(e) => {
                    tracing::warn!("opening a DM failed");
                    let shown = match e {
                        ChatError::Other(reason) if reason.len() < 40 => reason,
                        _ => "Couldn't open the chat".into(),
                    };
                    this.update(cx, |this, cx| {
                        this.opening = false;
                        this.error = Some(shown.into());
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }
}

impl Render for NewMessageDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let status = match (&self.error, self.opening) {
            (Some(error), _) => Some((error.clone(), theme.danger)),
            (None, true) => Some(("Opening…".into(), theme.muted_foreground)),
            (None, false) if self.searched && self.results.is_empty() => {
                Some(("Nobody found".into(), theme.muted_foreground))
            }
            _ => None,
        };
        let mut list = v_flex().gap_0p5();
        for (i, person) in self.results.iter().enumerate() {
            let picked = person.clone();
            list = list.child(
                v_flex()
                    .id(("person", i))
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.muted))
                    .child(div().text_sm().child(person.name.clone()))
                    .when_some(person.detail.clone(), |el, detail| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick(picked.clone(), window, cx)
                    })),
            );
        }
        v_flex()
            .gap_2()
            .child(Input::new(&self.input))
            .when_some(status, |el, (text, color)| {
                el.child(div().text_sm().text_color(color).child(text))
            })
            .child(list)
    }
}

impl Snak {
    pub(crate) fn open_direct_chat(
        &mut self,
        id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select(id, window, cx);
        // A chat created just now isn't in the sidebar yet.
        self.load_conversations(cx);
    }
}
