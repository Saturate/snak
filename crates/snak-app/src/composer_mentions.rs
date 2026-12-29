//! @mentions for a composer: typing `@` lists the conversation's members,
//! then people from the directory, and picking one puts their name in as a
//! mention the composer keeps whole.
//!
//! Wraps the view that shows the composer and captures the keys the list
//! takes before they reach it, the same way the emoji suggestions do.

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _,
    input::{Enter, Escape, IndentInline, MoveDown, MoveUp},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use snak_chat::{ChatBackend, ConversationId, Mention, PersonMatch, escape_html};
use snak_composer::{Composer, ComposerEvent, Draft, Token};

use crate::io;

const POPUP_WIDTH: f32 = 300.;
const SUGGESTION_LIMIT: usize = 8;
/// Longer than any name worth completing; past it `@` is just text.
const MAX_QUERY_BYTES: usize = 64;
/// Shorter queries match too much of the directory to be worth a request.
const MIN_DIRECTORY_QUERY: usize = 2;
/// Typing pauses this long before the directory is asked.
const SEARCH_DELAY: Duration = Duration::from_millis(250);

struct Suggestions {
    range: Range<usize>,
    matches: Vec<PersonMatch>,
    selected: usize,
}

pub struct ComposerMentions {
    input: Entity<Composer>,
    inner: AnyView,
    backend: Option<Arc<dyn ChatBackend>>,
    conversation: Option<ConversationId>,
    members: Vec<PersonMatch>,
    /// Another composer for the same conversation whose members this one
    /// uses, so each switch lists them once.
    members_from: Option<Entity<ComposerMentions>>,
    members_task: Option<Task<()>>,
    directory: Vec<PersonMatch>,
    searched: String,
    search: Option<Task<()>>,
    seen_at: Option<(u64, usize)>,
    suggestions: Option<Suggestions>,
    /// Where an `@` starts that Escape closed, so it stays closed while that
    /// name is typed.
    dismissed: Option<usize>,
    _subscriptions: Vec<Subscription>,
}

impl ComposerMentions {
    /// `inner` is the view that shows `input`. With `members_from`, the
    /// members come from that composer's list instead of a request of its own.
    pub fn new(
        input: Entity<Composer>,
        inner: AnyView,
        members_from: Option<Entity<ComposerMentions>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![
            cx.subscribe(&input, |this, _, event, cx| {
                if let ComposerEvent::Change = event {
                    this.refresh(cx);
                }
            }),
            cx.observe(&input, |_, _, cx| cx.notify()),
        ];
        if let Some(source) = &members_from {
            subscriptions.push(cx.observe(source, |this, _, cx| this.rematch(cx)));
        }
        Self {
            input,
            inner,
            backend: None,
            conversation: None,
            members: Vec::new(),
            members_from,
            members_task: None,
            directory: Vec::new(),
            searched: String::new(),
            search: None,
            seen_at: None,
            suggestions: None,
            dismissed: None,
            _subscriptions: subscriptions,
        }
    }

    /// Where the composer writes to, whose members come first.
    pub fn set_conversation(
        &mut self,
        backend: Option<Arc<dyn ChatBackend>>,
        conversation: Option<ConversationId>,
        cx: &mut Context<Self>,
    ) {
        let same_backend = match (&self.backend, &backend) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same_backend && self.conversation == conversation {
            return;
        }
        self.backend.clone_from(&backend);
        self.conversation.clone_from(&conversation);
        self.members.clear();
        self.directory.clear();
        self.searched.clear();
        self.search = None;
        self.suggestions = None;
        self.seen_at = None;
        self.members_task = match (backend, conversation) {
            _ if self.members_from.is_some() => None,
            (Some(backend), Some(id)) => Some(cx.spawn(async move |this, cx| {
                let found = io(async move { backend.members(&id).await }).await;
                this.update(cx, |this, cx| {
                    match found {
                        Ok(members) => this.members = members,
                        Err(_) => tracing::debug!("listing conversation members failed"),
                    }
                    this.rematch(cx);
                })
                .ok();
            })),
            _ => None,
        };
        cx.notify();
    }

    /// Brings the suggestions in line with the text and caret, which also
    /// change without an edit event (clicks, arrows, a cleared draft).
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let composer = self.input.read(cx);
        let at = (composer.revision(), composer.cursor(cx));
        if self.seen_at == Some(at) {
            return;
        }
        self.seen_at = Some(at);
        let draft = composer.draft(cx);
        let members = match &self.members_from {
            Some(source) => source.read(cx).members.clone(),
            None => self.members.clone(),
        };
        let Some((range, query)) = active_query(&draft.text, at.1, &draft.tokens) else {
            self.suggestions = None;
            self.dismissed = None;
            return;
        };
        if self.dismissed == Some(range.start) {
            self.suggestions = None;
            return;
        }
        self.dismissed = None;
        self.search_directory(&query, cx);
        let matches = rank(&members, &self.directory, &query, SUGGESTION_LIMIT);
        let selected = self
            .suggestions
            .as_ref()
            .filter(|s| s.range.start == range.start)
            .and_then(|s| s.matches.get(s.selected))
            .and_then(|was| matches.iter().position(|p| p.id == was.id))
            .unwrap_or(0);
        self.suggestions = (!matches.is_empty()).then_some(Suggestions {
            range,
            matches,
            selected,
        });
    }

    /// Ranks again after members or directory results came in.
    fn rematch(&mut self, cx: &mut Context<Self>) {
        self.seen_at = None;
        self.refresh(cx);
        cx.notify();
    }

    fn search_directory(&mut self, query: &str, cx: &mut Context<Self>) {
        let query = query.trim().to_string();
        if query.chars().count() < MIN_DIRECTORY_QUERY || query == self.searched {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.searched.clone_from(&query);
        self.search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DELAY).await;
            let found = io(async move { backend.search_people(&query).await }).await;
            this.update(cx, |this, cx| match found {
                Ok(people) => {
                    this.directory = people;
                    this.rematch(cx);
                }
                Err(_) => tracing::debug!("people search for a mention failed"),
            })
            .ok();
        }));
    }

    fn pick(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.suggestions.as_ref() else {
            return;
        };
        let Some(person) = s.matches.iter().find(|p| p.id == id) else {
            return;
        };
        let text = format!("@{}", person.name.trim());
        let key = person.id.clone();
        let typed = s.range.clone();
        self.suggestions = None;
        self.input.update(cx, |composer, cx| {
            let draft = composer.draft(cx);
            let range = typed.start..word_end(&draft.text, typed.end);
            let mut after = draft.text.get(range.end..).unwrap_or("").chars();
            let space_follows = after
                .next()
                .is_some_and(|next| next.is_whitespace() || closes(next, after.next()));
            composer.insert_token(range, &text, key, window, cx);
            if !space_follows {
                composer.insert(" ", window, cx);
            }
        });
        self.refresh(cx);
        cx.notify();
    }

    /// Whether the suggestions take the keys now: only while they show and
    /// the composer has focus.
    fn listening(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        self.refresh(cx);
        self.suggestions.is_some() && self.input.read(cx).focus_handle(cx).is_focused(window)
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
        let selected = self
            .suggestions
            .as_ref()
            .and_then(|s| s.matches.get(s.selected))
            .map(|p| p.id.clone());
        if let Some(id) = selected {
            cx.stop_propagation();
            self.pick(&id, window, cx);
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
            .id("mention-suggestions")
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
            .children(s.matches.iter().enumerate().map(|(i, person)| {
                let id = person.id.clone();
                v_flex()
                    .id(("mention-suggestion", i))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(i == s.selected, |el| el.bg(theme.accent))
                    .hover(|el| el.bg(theme.muted))
                    .on_click(cx.listener(move |this, _, window, cx| this.pick(&id, window, cx)))
                    .child(div().text_sm().truncate().child(person.name.clone()))
                    .when_some(person.detail.clone(), |el, detail| {
                        el.child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        )
                    })
            }))
    }
}

impl Render for ComposerMentions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let showing = self.listening(window, cx);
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
            .child(self.inner.clone())
            .when_some(suggestions, |el, popup| {
                el.child(deferred(popup).with_priority(1))
            })
    }
}

/// The `@name` being typed at `cursor`: the range from the `@` to the caret,
/// and the text after the `@`. An `@` counts at the start of a word only, so
/// mail addresses don't open the list, and never inside a mention.
fn active_query(text: &str, cursor: usize, tokens: &[Token]) -> Option<(Range<usize>, String)> {
    let before = text.get(..cursor)?;
    let at = before.rfind('@')?;
    let query = &before[at + 1..];
    let opens_word = before[..at].chars().next_back().is_none_or(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '(' | '[' | '"' | '\'' | '*' | '_' | '~' | '“' | '‘' | '«'
            )
    });
    let plain = !query.contains(['\n', '\r', '@'])
        && !query.starts_with(char::is_whitespace)
        && !query.contains("  ")
        && query.len() <= MAX_QUERY_BYTES;
    let in_token = tokens
        .iter()
        .any(|t| t.range.start < cursor && t.range.end > at);
    (opens_word && plain && !in_token).then(|| (at..cursor, query.to_string()))
}

/// Characters that close what comes before them, so a picked mention needs
/// no space in front of them.
const CLOSERS: &str = ")]},.!?:;’”…»）。、";

/// Quotes and Markdown markers, which close what comes before them only when
/// no word follows them: `**hi @sa|**` ends bold, `@sa|*x*` starts italics.
const CLOSERS_AT_WORD_END: &str = "'\"*_~`";

/// Whether `next` ends what's typed before it, given the character after it.
fn closes(next: char, after: Option<char>) -> bool {
    CLOSERS.contains(next)
        || (CLOSERS_AT_WORD_END.contains(next) && !after.is_some_and(always_in_name))
}

/// Letters, digits and combining marks always belong to a name.
fn always_in_name(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(
            c,
            '\u{300}'..='\u{36f}'
                | '\u{1ab0}'..='\u{1aff}'
                | '\u{1dc0}'..='\u{1dff}'
                | '\u{20d0}'..='\u{20ff}'
                | '\u{fe20}'..='\u{fe2f}'
        )
}

/// Where the name the caret is in ends, so picking from `@ma|ja` replaces all
/// of `@maja`. Letters, digits and combining marks continue a name; `_`, `'`
/// and `’` continue it when a letter or digit follows, and `.` and `-` when a
/// lowercase letter or digit does, so `@sa|.Then` keeps the next sentence.
/// Anything else ends it.
fn word_end(text: &str, from: usize) -> usize {
    let Some(rest) = text.get(from..) else {
        return from;
    };
    let mut end = from;
    let mut chars = rest.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let joins = chars.peek().is_some_and(|&(_, next)| match c {
            '_' | '\'' | '’' => next.is_alphanumeric(),
            '.' | '-' => next.is_lowercase() || next.is_numeric(),
            _ => false,
        });
        if !(always_in_name(c) || joins) {
            break;
        }
        end = from + at + c.len_utf8();
    }
    end
}

/// How well `person` fits `query`: 0 for a name that starts with it, 1 for a
/// later word of the name, 2 for the detail (mail or title). `None` when it
/// doesn't fit.
fn fit(person: &PersonMatch, query: &str) -> Option<u8> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Some(0);
    }
    let name = person.name.to_lowercase();
    if name.starts_with(&query) {
        return Some(0);
    }
    let later_word = name
        .match_indices(|c: char| c.is_whitespace() || matches!(c, '-' | '.'))
        .any(|(at, sep)| name[at + sep.len()..].starts_with(&query));
    if later_word {
        return Some(1);
    }
    person
        .detail
        .as_deref()
        .is_some_and(|detail| detail.to_lowercase().starts_with(&query))
        .then_some(2)
}

/// Members that fit `query` first, best fit first, then directory matches
/// that aren't members, at most `limit` in all.
fn rank(
    members: &[PersonMatch],
    directory: &[PersonMatch],
    query: &str,
    limit: usize,
) -> Vec<PersonMatch> {
    let mut fitting: Vec<(u8, &PersonMatch)> = members
        .iter()
        .filter_map(|p| fit(p, query).map(|f| (f, p)))
        .collect();
    fitting.sort_by_key(|(f, _)| *f);
    let mut out: Vec<PersonMatch> = fitting.into_iter().map(|(_, p)| p.clone()).collect();
    let mut others: Vec<(u8, &PersonMatch)> = directory
        .iter()
        .filter(|p| !members.iter().any(|m| m.id == p.id))
        .filter_map(|p| fit(p, query).map(|f| (f, p)))
        .collect();
    others.sort_by_key(|(f, _)| *f);
    for (_, person) in others {
        if !out.iter().any(|p| p.id == person.id) {
            out.push(person.clone());
        }
    }
    out.truncate(limit);
    out
}

/// What sending `draft` takes: the HTML to send, with each mention written by
/// `mention_html`; the same message as Snak shows it until the service's copy
/// arrives, with mentions as links to the person; and the mentions in order.
pub fn message_html(
    draft: &Draft,
    allow_link: impl Fn(&str) -> bool + Copy,
    mention_html: impl Fn(usize, &Mention) -> String,
) -> (String, String, Vec<Mention>) {
    let mention = |token: &Token, text: &str| Mention {
        person: token.key.clone(),
        display: text.strip_prefix('@').unwrap_or(text).to_string(),
    };
    let mut mentions = Vec::new();
    let html = snak_composer::draft_to_html(draft, allow_link, |token, text| {
        let found = mention(token, text);
        let html = mention_html(mentions.len(), &found);
        mentions.push(found);
        html
    });
    let shown = snak_composer::draft_to_html(draft, allow_link, |token, text| {
        let found = mention(token, text);
        format!(
            "<a href=\"snak://mention/{}\">@{}</a>",
            escape_html(&found.person),
            escape_html(&found.display)
        )
    });
    (html, shown, mentions)
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};
    use snak_chat::{PersonMatch, escape_html};
    use snak_composer::{Composer, Draft, Token};

    use std::sync::Arc;

    use snak_chat::{
        BoxFuture, ChatBackend, ChatError, Conversation, ConversationId, Event, Me, MessageId,
        MessagesPage,
    };

    use super::{ComposerMentions, active_query, message_html, rank, word_end};

    fn person(id: &str, name: &str, detail: Option<&str>) -> PersonMatch {
        PersonMatch {
            id: id.into(),
            name: name.into(),
            detail: detail.map(str::to_string),
        }
    }

    fn token(range: Range<usize>, key: &str) -> Token {
        Token {
            range,
            key: key.into(),
        }
    }

    fn ids(people: &[PersonMatch]) -> Vec<&str> {
        people.iter().map(|p| p.id.as_str()).collect()
    }

    fn mentions_view(
        cx: &mut TestAppContext,
    ) -> (Entity<ComposerMentions>, &mut VisualTestContext) {
        cx.update(gpui_kit::component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| Composer::new("Message", window, cx));
            let mut this = ComposerMentions::new(input.clone(), input.into(), None, cx);
            this.members = vec![
                person("sara", "Sara Lind", None),
                person("jonas", "Jonas Berg", Some("Backend Engineer")),
            ];
            this
        });
        view.update_in(cx, |this, window, cx| {
            this.input
                .update(cx, |composer, cx| composer.focus(window, cx))
        });
        (view, cx)
    }

    fn shown(view: &Entity<ComposerMentions>, cx: &mut VisualTestContext) -> Vec<String> {
        view.read_with(cx, |this, _| {
            this.suggestions
                .as_ref()
                .map(|s| s.matches.iter().map(|p| p.id.clone()).collect())
                .unwrap_or_default()
        })
    }

    fn typed(view: &Entity<ComposerMentions>, cx: &mut VisualTestContext) -> Draft {
        view.read_with(cx, |this, cx| this.input.read(cx).draft(cx))
    }

    #[gpui_kit::test]
    fn typing_at_lists_members_and_enter_inserts_a_mention(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        cx.simulate_input("hi @");
        cx.run_until_parked();
        assert_eq!(shown(&view, cx), ["sara", "jonas"]);
        cx.simulate_input("be");
        cx.run_until_parked();
        assert_eq!(shown(&view, cx), ["jonas"]);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let draft = typed(&view, cx);
        assert_eq!(draft.text, "hi @Jonas Berg ");
        assert_eq!(draft.tokens.len(), 1);
        assert_eq!(draft.tokens[0].key, "jonas");
        assert_eq!(draft.token_text(&draft.tokens[0]), Some("@Jonas Berg"));
        assert!(shown(&view, cx).is_empty());
    }

    #[gpui_kit::test]
    fn arrows_choose_and_escape_closes(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        cx.simulate_input("@");
        cx.simulate_keystrokes("down tab");
        cx.run_until_parked();
        assert_eq!(typed(&view, cx).text, "@Jonas Berg ");
        cx.simulate_input("@s");
        cx.run_until_parked();
        assert_eq!(shown(&view, cx), ["sara"]);
        cx.simulate_keystrokes("escape");
        cx.simulate_input("a");
        cx.run_until_parked();
        assert!(shown(&view, cx).is_empty());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(typed(&view, cx).tokens.len(), 1);
    }

    #[gpui_kit::test]
    fn backspace_after_a_picked_mention_removes_it(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        cx.simulate_input("@sa");
        cx.simulate_keystrokes("enter backspace backspace");
        cx.run_until_parked();
        let draft = typed(&view, cx);
        assert_eq!(draft.text, "");
        assert!(draft.tokens.is_empty());
    }

    #[gpui_kit::test]
    fn a_picked_name_loses_stray_whitespace(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        view.update(cx, |this, _| {
            this.members = vec![person("ida", " Ida Kjær \t", None)];
        });
        cx.simulate_input("@id");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let draft = typed(&view, cx).trimmed();
        assert_eq!(draft.text, "@Ida Kjær");
        assert_eq!(draft.tokens.len(), 1);
    }

    #[gpui_kit::test]
    fn the_thread_composer_uses_the_main_composers_members(cx: &mut TestAppContext) {
        let (main, cx) = mentions_view(cx);
        let follower = cx.update(|window, cx| {
            let input = cx.new(|cx| Composer::new("Reply", window, cx));
            input.update(cx, |composer, cx| composer.set_markdown("@", window, cx));
            cx.new(|cx| ComposerMentions::new(input.clone(), input.into(), Some(main.clone()), cx))
        });
        follower.update(cx, |this, cx| this.rematch(cx));
        assert_eq!(shown(&follower, cx), ["sara", "jonas"]);
        assert!(shown(&main, cx).is_empty());
    }

    #[gpui_kit::test]
    fn the_highlighted_person_stays_chosen_when_results_reorder(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        view.update(cx, |this, cx| {
            this.directory = vec![
                person("josefine", "Josefine Ahl", None),
                person("joakim", "Joakim Ek", None),
            ];
            this.rematch(cx);
        });
        cx.simulate_input("@jo");
        cx.simulate_keystrokes("down down");
        cx.run_until_parked();
        view.update(cx, |this, cx| {
            this.directory = vec![
                person("jon", "Jon Snø", None),
                person("jomar", "Jomar Lie", None),
                person("joakim", "Joakim Ek", None),
            ];
            this.rematch(cx);
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let draft = typed(&view, cx);
        assert_eq!(draft.tokens[0].key, "joakim");
    }

    #[gpui_kit::test]
    fn picking_mid_word_replaces_the_word_and_adds_no_second_space(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        cx.simulate_input("@sara ok");
        cx.simulate_keystrokes("left left left left left");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let draft = typed(&view, cx);
        assert_eq!(draft.text, "@Sara Lind ok");
        assert_eq!(draft.token_text(&draft.tokens[0]), Some("@Sara Lind"));
    }

    struct FailingDirectory(std::sync::atomic::AtomicUsize);

    impl ChatBackend for FailingDirectory {
        fn me(&self) -> &Me {
            unreachable!()
        }
        fn conversations(&self) -> BoxFuture<'_, Vec<Conversation>> {
            unreachable!()
        }
        fn messages<'a>(&'a self, _: &'a ConversationId) -> BoxFuture<'a, MessagesPage> {
            unreachable!()
        }
        fn older_messages<'a>(
            &'a self,
            _: &'a ConversationId,
            _: &'a str,
        ) -> BoxFuture<'a, MessagesPage> {
            unreachable!()
        }
        fn send<'a>(
            &'a self,
            _: &'a ConversationId,
            _: Option<&'a MessageId>,
            _: &'a str,
        ) -> BoxFuture<'a, ()> {
            unreachable!()
        }
        fn mark_read<'a>(&'a self, _: &'a ConversationId) -> BoxFuture<'a, ()> {
            unreachable!()
        }
        fn image<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Vec<u8>> {
            unreachable!()
        }
        fn call_url(&self, _: &ConversationId) -> Option<String> {
            None
        }
        fn subscribe(self: Arc<Self>) -> tokio::sync::mpsc::Receiver<Event> {
            unreachable!()
        }
        fn search_people<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Vec<PersonMatch>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(ChatError::Other("offline".into())) })
        }
    }

    fn wait_out_searches(cx: &mut VisualTestContext) {
        for _ in 0..20 {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(300));
            std::thread::sleep(std::time::Duration::from_millis(20));
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn a_failed_search_is_not_repeated_until_the_query_changes(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (view, cx) = mentions_view(cx);
        let backend = Arc::new(FailingDirectory(Default::default()));
        let shared: Arc<dyn ChatBackend> = backend.clone();
        view.update(cx, |this, _| this.backend = Some(shared));
        let calls = || backend.0.load(std::sync::atomic::Ordering::SeqCst);
        cx.simulate_input("@jo");
        wait_out_searches(cx);
        assert_eq!(calls(), 1);
        cx.simulate_input("n");
        wait_out_searches(cx);
        assert_eq!(calls(), 2);
        cx.simulate_keystrokes("backspace");
        wait_out_searches(cx);
        assert_eq!(calls(), 3);
    }

    #[gpui_kit::test]
    fn picking_before_a_closing_bracket_keeps_it(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        cx.simulate_input("(@sa)");
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(typed(&view, cx).text, "(@Sara Lind)");
    }

    #[gpui_kit::test]
    fn picking_mid_word_stops_at_punctuation(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        cx.simulate_input("@saxx, hi");
        cx.simulate_keystrokes("left left left left left left");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(typed(&view, cx).text, "@Sara Lind, hi");
    }

    fn pick_at(typed_text: &str, lefts: usize, cx: &mut TestAppContext) -> Draft {
        let (view, cx) = mentions_view(cx);
        cx.simulate_input(typed_text);
        for _ in 0..lefts {
            cx.simulate_keystrokes("left");
        }
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        typed(&view, cx)
    }

    #[gpui_kit::test]
    fn picking_inside_italic_keeps_the_closing_marker(cx: &mut TestAppContext) {
        assert_eq!(pick_at("_hi @sa_", 1, cx).text, "_hi @Sara Lind_");
    }

    #[gpui_kit::test]
    fn picking_inside_bold_keeps_it_bold(cx: &mut TestAppContext) {
        let draft = pick_at("**hi @sa**", 2, cx);
        let (html, ..) = message_html(&draft, |_| true, |i, _| format!("<m{i}>"));
        assert_eq!(draft.text, "**hi @Sara Lind**");
        assert_eq!(html, "<p><b>hi <m0></b></p>");
    }

    #[gpui_kit::test]
    fn a_quote_that_opens_a_word_still_gets_a_space(cx: &mut TestAppContext) {
        assert_eq!(pick_at("@sa\"x\"", 3, cx).text, "@Sara Lind \"x\"");
    }

    #[gpui_kit::test]
    fn picking_before_the_next_sentence_keeps_it(cx: &mut TestAppContext) {
        assert_eq!(pick_at("@sa.Then", 5, cx).text, "@Sara Lind.Then");
    }

    #[gpui_kit::test]
    fn a_marker_that_opens_a_word_still_gets_a_space(cx: &mut TestAppContext) {
        assert_eq!(pick_at("@sa*x*", 3, cx).text, "@Sara Lind *x*");
    }

    #[gpui_kit::test]
    fn an_at_right_after_an_opening_marker_opens_the_list(cx: &mut TestAppContext) {
        assert_eq!(pick_at("_@sa_", 1, cx).text, "_@Sara Lind_");
    }

    #[gpui_kit::test]
    fn a_closing_quote_gets_no_space(cx: &mut TestAppContext) {
        assert_eq!(pick_at("\"@sa\"", 1, cx).text, "\"@Sara Lind\"");
    }

    #[gpui_kit::test]
    fn a_click_on_a_vanished_row_keeps_the_list(cx: &mut TestAppContext) {
        let (view, cx) = mentions_view(cx);
        cx.simulate_input("@");
        cx.run_until_parked();
        view.update_in(cx, |this, window, cx| this.pick("gone", window, cx));
        assert_eq!(shown(&view, cx), ["sara", "jonas"]);
        assert_eq!(typed(&view, cx).text, "@");
    }

    #[test]
    fn a_name_ends_at_punctuation_that_is_not_part_of_it() {
        assert_eq!(word_end("(@sa)", 4), 4);
        assert_eq!(word_end("@maja, hi", 3), 5);
        assert_eq!(word_end("@o'ne.il-x! ok", 2), 10);
        assert_eq!(word_end("@ma.", 3), 3);
        assert_eq!(word_end("@ma@x", 3), 3);
        assert_eq!(word_end("@æø å", 1), 5);
        assert_eq!(word_end("ab", 9), 9);
        assert_eq!(word_end("@re\u{301}ne x", 1), 7);
        assert_eq!(word_end("@ann_b x", 1), 6);
        assert_eq!(word_end("@o’neil x", 1), 9);
        assert_eq!(word_end("_hi @sa_ x", 7), 7);
        assert_eq!(word_end("@sa» x", 3), 3);
        assert_eq!(word_end("@sa… x", 3), 3);
        assert_eq!(word_end("@sa🎉 x", 3), 3);
        assert_eq!(word_end("‘@sa’ x", 6), 6);
        assert_eq!(word_end("@sa“x", 3), 3);
        assert_eq!(word_end("@sa。", 3), 3);
        assert_eq!(word_end("@ma’s x", 3), 7);
        assert_eq!(word_end("@ma's x", 3), 5);
        assert_eq!(word_end("@a_b.c-d x", 1), 8);
        assert_eq!(word_end("@sa.Then", 3), 3);
        assert_eq!(word_end("@sa-Bo", 3), 3);
        assert_eq!(word_end("@sa-1", 3), 5);
    }

    #[test]
    fn an_at_starting_a_word_opens_the_query() {
        assert_eq!(active_query("hi @ma", 6, &[]), Some((3..6, "ma".into())));
        assert_eq!(active_query("@", 1, &[]), Some((0..1, String::new())));
        assert_eq!(
            active_query("(@maja h", 8, &[]),
            Some((1..8, "maja h".into()))
        );
    }

    #[test]
    fn mail_addresses_and_finished_names_open_nothing() {
        assert_eq!(active_query("me@example", 10, &[]), None);
        assert_eq!(active_query("@ ma", 4, &[]), None);
        assert_eq!(active_query("@maja  x", 8, &[]), None);
        assert_eq!(active_query("@maja\nx", 7, &[]), None);
        assert_eq!(active_query("@ma", 1, &[]), Some((0..1, String::new())));
        assert_eq!(active_query("**@sa", 5, &[]), Some((2..5, "sa".into())));
        assert_eq!(active_query("«@sa", 5, &[]), Some((2..5, "sa".into())));
    }

    #[test]
    fn an_at_inside_a_mention_opens_nothing() {
        let tokens = [token(0..10, "maja")];
        assert_eq!(active_query("@Maja Holm hi", 13, &tokens), None);
        assert_eq!(
            active_query("@Maja Holm @jo", 14, &tokens),
            Some((11..14, "jo".into()))
        );
    }

    #[test]
    fn members_come_first_then_the_directory() {
        let members = [
            person("sara", "Sara Lind", None),
            person("jonas", "Jonas Berg", None),
        ];
        let directory = [
            person("jonas", "Jonas Berg", None),
            person("josefine", "Josefine Ahl", None),
            person("bo", "Bo Jo", None),
        ];
        assert_eq!(
            ids(&rank(&members, &directory, "jo", 8)),
            ["jonas", "josefine", "bo"]
        );
        assert_eq!(ids(&rank(&members, &[], "", 8)), ["sara", "jonas"]);
        assert_eq!(ids(&rank(&members, &directory, "", 1)), ["sara"]);
    }

    #[test]
    fn names_match_by_any_word_and_details_last() {
        let members = [
            person("a", "Omar Haddad", Some("hal@example.com")),
            person("b", "Ida Kjær-Hansen", None),
            person("c", "Hans Lund", None),
        ];
        assert_eq!(ids(&rank(&members, &[], "ha", 8)), ["c", "a", "b"]);
        assert_eq!(ids(&rank(&members, &[], "HAL", 8)), ["a"]);
        assert_eq!(ids(&rank(&members, &[], "omar h", 8)), ["a"]);
        assert!(rank(&members, &[], "zz", 8).is_empty());
    }

    #[test]
    fn mentions_are_numbered_in_the_order_they_appear() {
        let draft = Draft {
            text: "@Maja Holm and @Jo <3 `@Code`".into(),
            tokens: vec![
                token(0..10, "maja"),
                token(15..18, "jo"),
                token(23..28, "x"),
            ],
        };
        let (html, shown, mentions) = message_html(
            &draft,
            |_| false,
            |i, m| format!("[{i}:{}]", escape_html(&m.display)),
        );
        assert_eq!(
            html,
            "<p>[0:Maja Holm] and [1:Jo] &lt;3 <code>@Code</code></p>"
        );
        assert_eq!(
            shown,
            r#"<p><a href="snak://mention/maja">@Maja Holm</a> and <a href="snak://mention/jo">@Jo</a> &lt;3 <code>@Code</code></p>"#
        );
        assert_eq!(
            mentions
                .iter()
                .map(|m| (m.person.as_str(), m.display.as_str()))
                .collect::<Vec<_>>(),
            [("maja", "Maja Holm"), ("jo", "Jo")]
        );
    }

    #[test]
    fn mention_names_cannot_carry_markup() {
        let draft = Draft {
            text: "@<img src=x>".into(),
            tokens: vec![token(0..12, "x\"><script>")],
        };
        let (_, shown, _) = message_html(&draft, |_| true, |_, m| escape_html(&m.display));
        assert!(!shown.contains("<img"));
        assert!(!shown.contains("<script>"));
    }

    #[test]
    fn markdown_around_a_mention_still_formats() {
        let draft = Draft {
            text: "**@Ann_B** hi".into(),
            tokens: vec![token(2..8, "ann")],
        };
        let (html, _, mentions) = message_html(&draft, |_| true, |i, _| format!("<m{i}>"));
        assert_eq!(html, "<p><b><m0></b> hi</p>");
        assert_eq!(mentions.len(), 1);
    }
}
