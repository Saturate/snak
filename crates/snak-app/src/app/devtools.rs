//! What the devtools endpoint reads from and does to the main view. Titles,
//! names and typed text appear only when `reveal` is set, which is the demo
//! workspace; ids, flags and counts always do.

use gpui_kit::component::WindowExt as _;
use serde_json::{Value, json};

use super::*;
use crate::devtools::actions::AppAction;

fn kind(conversation: &Conversation) -> &'static str {
    match conversation.kind {
        snak_chat::ConversationKind::Channel { .. } => "channel",
        snak_chat::ConversationKind::Direct => "dm",
        snak_chat::ConversationKind::Group => "group",
    }
}

/// Dialogs live in GPUI Kit's root view; a window opened without one, as in
/// tests, has none.
fn dialog_open(window: &mut Window, cx: &mut App) -> bool {
    window.root::<gpui_kit::base::Root>().flatten().is_some() && window.has_active_dialog(cx)
}

impl Snak {
    fn devtools_screen(&self) -> &'static str {
        match self.screen {
            Screen::Starting => "starting",
            Screen::Login { .. } => "login",
            Screen::Main => "main",
        }
    }

    fn devtools_main_view(&self) -> &'static str {
        if self.searching {
            "search"
        } else if self.showing_timeline {
            "timeline"
        } else if self.showing_threads {
            "threads"
        } else if self.showing_unreads || self.selected_conversation().is_none() {
            "unreads"
        } else {
            "conversation"
        }
    }

    fn devtools_conversation(&self, c: &Conversation, reveal: bool) -> Value {
        let mut out = json!({
            "id": c.id.0,
            "kind": kind(c),
            "unread": c.unread,
            "muted": self.is_muted(c),
        });
        if let Some(count) = self.unread_counts.get(&c.id).and_then(|u| u.count) {
            out["unread_count"] = json!(count);
        }
        if reveal {
            out["title"] = json!(c.title);
            if let Some(group) = c.group() {
                out["team"] = json!(group.name);
            }
        }
        out
    }

    /// A section's key holds the name the user typed, so outside the demo
    /// it becomes the section's position.
    fn devtools_header_key(&self, key: &str, reveal: bool) -> String {
        if reveal || !key.starts_with("section:") {
            return key.to_string();
        }
        match self
            .prefs
            .sections
            .iter()
            .position(|s| crate::prefs::group_key("section", &s.name) == key)
        {
            Some(index) => format!("section:{index}"),
            None => "section".to_string(),
        }
    }

    fn devtools_focus(&self, window: &Window, cx: &App) -> &'static str {
        if self.composer.read(cx).focus_handle(cx).is_focused(window) {
            "composer"
        } else if self
            .thread_composer
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            "thread_composer"
        } else if self.jump.read(cx).focus_handle(cx).is_focused(window) {
            "jump"
        } else if self
            .search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            "search"
        } else if self.focus.is_focused(window) {
            "main"
        } else if window.focused(cx).is_some() {
            "other"
        } else {
            "none"
        }
    }

    fn devtools_panels(&self, window: &mut Window, cx: &mut App) -> Value {
        json!({
            "thread": self.thread_root.is_some(),
            "profile": self.profile.is_some() && self.thread_root.is_none(),
            "image_viewer": self.image_viewer.is_some(),
            "dialog": dialog_open(window, cx),
            "call": self.active_call.is_some(),
            "ringing": self.ringing.is_some(),
        })
    }

    /// The app's state for `app_state`.
    pub(crate) fn devtools_state(
        &self,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Value {
        let unread: Vec<Value> = self
            .conversations
            .iter()
            .filter(|c| c.unread)
            .map(|c| {
                json!({
                    "id": c.id.0,
                    "count": self.unread_counts.get(&c.id).and_then(|u| u.count),
                    "muted": self.is_muted(c),
                })
            })
            .collect();
        let viewport = window.viewport_size();
        let mut out = json!({
            "demo": reveal,
            "screen": self.devtools_screen(),
            "live": self.live,
            "main_view": self.devtools_main_view(),
            "selected_conversation": self
                .selected_conversation()
                .map(|c| self.devtools_conversation(c, reveal)),
            "thread_root": self.thread_root.as_ref().map(|id| id.0.clone()),
            "panels": self.devtools_panels(window, cx),
            "focus": self.devtools_focus(window, cx),
            "conversations": self.conversations.len(),
            "messages_loaded": self.rows.len(),
            "unread": {
                "conversations": unread.len(),
                "by_conversation": unread,
            },
            "sidebar_filtering": !self.query(cx).is_empty(),
            "unreads_only": self.prefs.unreads_only,
            "has_error": self.error.is_some(),
            "window": {
                "active": window.is_window_active(),
                "width": f32::from(viewport.width),
                "height": f32::from(viewport.height),
            },
        });
        if reveal {
            out["service"] = json!(self.connector.service_name());
            out["error"] = json!(self.error.as_ref().map(|e| e.to_string()));
            out["sidebar_query"] = json!(self.query(cx));
        }
        out
    }

    /// A structured description of what `render` draws, for `view_tree`:
    /// GPUI keeps no element tree an app can read back.
    pub(crate) fn devtools_view_tree(
        &self,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Value {
        let screen = self.devtools_screen();
        let mut children = Vec::new();
        if !matches!(self.screen, Screen::Main) {
            children.push(json!({ "type": screen }));
            return json!({
                "source": "snak state; GPUI exposes no element tree",
                "root": { "type": "window", "screen": screen, "children": children },
            });
        }
        children.push(json!({ "type": "title_bar" }));
        if self.active_call.is_some() {
            children.push(json!({ "type": "call_bar" }));
        }
        if self.ringing.is_some() {
            children.push(json!({ "type": "ringing" }));
        }

        let query = self.query(cx);
        let rows: Vec<Value> = self
            .sidebar_rows(&query, cx)
            .iter()
            .map(|row| match row {
                SidebarRow::Header(header) => {
                    let mut out = json!({
                        "type": "header",
                        "key": self.devtools_header_key(&header.key, reveal),
                        "depth": header.depth,
                        "collapsed": header.collapsed,
                    });
                    if reveal {
                        out["label"] = json!(header.label);
                    }
                    out
                }
                SidebarRow::Item {
                    conversation,
                    depth,
                    ..
                } => {
                    let mut out = self.devtools_conversation(conversation, reveal);
                    out["type"] = json!("conversation");
                    out["depth"] = json!(depth);
                    out["selected"] = json!(self.selected.as_ref() == Some(&conversation.id));
                    out
                }
            })
            .collect();
        children.push(json!({ "type": "sidebar", "rows": rows }));

        let mut main = json!({ "type": self.devtools_main_view() });
        match self.devtools_main_view() {
            "conversation" => {
                if let Some(c) = self.selected_conversation() {
                    main["conversation"] = self.devtools_conversation(c, reveal);
                }
                main["messages"] = json!(self.rows.len());
                main["composer_empty"] = json!(self.composer.read(cx).markdown(cx).is_empty());
            }
            "threads" => main["threads"] = json!(self.my_threads.len()),
            "timeline" => {
                main["rows"] = json!(self.timeline_rows.len());
                main["loading"] = json!(self.timeline_loading);
            }
            "search" => main["results"] = json!(self.search_results.len()),
            _ => {}
        }
        children.push(main);

        if let Some(root) = &self.thread_root {
            children.push(json!({
                "type": "thread",
                "root_id": root.0,
                "messages": self.thread_rows.len(),
            }));
        } else if let Some(profile) = &self.profile {
            let mut out = json!({ "type": "profile", "messages": self.profile_rows.len() });
            if reveal {
                out["name"] = json!(profile.display_name);
            }
            children.push(out);
        }
        children.push(json!({ "type": "status_bar" }));
        if let Some(viewer) = &self.image_viewer {
            children.push(json!({
                "type": "image_viewer",
                "index": viewer.index,
                "images": viewer.images.len(),
            }));
        }
        if dialog_open(window, cx) {
            children.push(json!({ "type": "dialog" }));
        }
        json!({
            "source": "snak state; GPUI exposes no element tree",
            "root": { "type": "window", "screen": screen, "children": children },
        })
    }

    /// Runs one allow-listed action, the way its key binding or menu would.
    pub(crate) fn devtools_run(
        &mut self,
        action: AppAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Value, String> {
        match action {
            AppAction::OpenConversation(id) => {
                if !self.conversations.iter().any(|c| c.id == id) {
                    return Err("no conversation with that id".into());
                }
                self.select(id, window, cx);
            }
            AppAction::CloseDialog => window.close_dialog(cx),
            other => {
                let Some(gpui_action) = other.gpui_action() else {
                    return Err("that action has no GPUI binding".into());
                };
                if window.focused(cx).is_none() {
                    window.focus(&self.focus, cx);
                }
                window.dispatch_action(gpui_action, cx);
            }
        }
        cx.notify();
        Ok(json!({ "dispatched": true }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::TestAppContext;

    use super::{Screen, Snak};
    use crate::devtools::actions::AppAction;
    use crate::{settings::Settings, theme};

    const READY_WITHIN: Duration = Duration::from_secs(10);

    fn signed_in(cx: &mut TestAppContext) -> gpui_kit::WindowHandle<Snak> {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_kit::init(cx);
            theme::install(cx);
            cx.set_global(Settings::default());
        });
        let window = cx.add_window(|window, cx| Snak::new(crate::demo_connector(), window, cx));
        let start = std::time::Instant::now();
        while start.elapsed() < READY_WITHIN {
            cx.run_until_parked();
            let ready = window
                .read_with(cx, |snak, _| {
                    matches!(snak.screen, Screen::Main) && !snak.conversations.is_empty()
                })
                .unwrap_or(false);
            if ready {
                return window;
            }
            std::thread::sleep(Duration::from_millis(20));
            cx.executor().advance_clock(Duration::from_millis(20));
        }
        panic!("the demo never signed in");
    }

    #[gpui_kit::test]
    fn opening_a_conversation_shows_in_the_state_without_titles_outside_the_demo(
        cx: &mut TestAppContext,
    ) {
        let window = signed_in(cx);
        window
            .update(cx, |snak, _, _| {
                snak.prefs.sections.push(crate::prefs::Section {
                    name: "Secret Project".into(),
                    members: vec!["dm-maja".into()],
                });
            })
            .expect("window open");
        let ran = window
            .update(cx, |snak, window, cx| {
                snak.devtools_run(
                    AppAction::OpenConversation(snak_chat::ConversationId("eng-backend".into())),
                    window,
                    cx,
                )
            })
            .expect("window open");
        assert!(ran.is_ok());
        cx.run_until_parked();
        let (revealed, hidden) = window
            .update(cx, |snak, window, cx| {
                (
                    snak.devtools_state(true, window, cx),
                    snak.devtools_state(false, window, cx),
                )
            })
            .expect("window open");
        assert_eq!(revealed["main_view"], "conversation");
        assert_eq!(revealed["selected_conversation"]["id"], "eng-backend");
        assert!(revealed["selected_conversation"]["title"].is_string());
        assert_eq!(hidden["selected_conversation"]["id"], "eng-backend");
        assert!(hidden["selected_conversation"].get("title").is_none());
        assert!(hidden.get("service").is_none());

        let tree = window
            .update(cx, |snak, window, cx| {
                snak.devtools_view_tree(false, window, cx)
            })
            .expect("window open");
        let text = tree.to_string();
        assert!(text.contains("\"sidebar\""));
        assert!(!text.contains("\"title\""));
        assert!(!text.contains("\"label\""));
        assert!(!text.contains("Secret Project"));
        assert!(text.contains("\"section:0\""));
        let revealed_tree = window
            .update(cx, |snak, window, cx| {
                snak.devtools_view_tree(true, window, cx)
            })
            .expect("window open");
        assert!(revealed_tree.to_string().contains("Secret Project"));
    }

    #[gpui_kit::test]
    fn an_unknown_conversation_is_refused(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        let ran = window
            .update(cx, |snak, window, cx| {
                snak.devtools_run(
                    AppAction::OpenConversation(snak_chat::ConversationId("nope".into())),
                    window,
                    cx,
                )
            })
            .expect("window open");
        assert!(ran.is_err());
    }
}
