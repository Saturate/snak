use std::collections::HashMap;

use chrono::{DateTime, Local, NaiveDate, Utc};
use snak_chat::{ConversationId, Message, MessageId, MessagesPage};

#[derive(Clone, Debug)]
pub enum Row {
    Day(NaiveDate),
    Conversation {
        id: ConversationId,
        title: String,
        first: MessageId,
    },
    Message {
        conversation: ConversationId,
        message: Message,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RowKey {
    Day(NaiveDate),
    Conversation(ConversationId, MessageId),
    Message(ConversationId, MessageId),
}

impl Row {
    fn key(&self) -> RowKey {
        match self {
            Row::Day(day) => RowKey::Day(*day),
            Row::Conversation { id, first, .. } => RowKey::Conversation(id.clone(), first.clone()),
            Row::Message {
                conversation,
                message,
            } => RowKey::Message(conversation.clone(), message.id.clone()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Reset,
    Splice {
        replace_front: usize,
        insert_front: usize,
        append: usize,
    },
}

pub fn change(old: &[Row], new: &[Row]) -> Change {
    let Some(first_message) = old.iter().position(|r| matches!(r, Row::Message { .. })) else {
        return Change::Reset;
    };
    let anchor = old[first_message].key();
    let Some(at) = new.iter().position(|r| r.key() == anchor) else {
        return Change::Reset;
    };
    let kept = &old[first_message..];
    let Some(matched) = new.get(at..at + kept.len()) else {
        return Change::Reset;
    };
    if kept.iter().zip(matched).any(|(a, b)| a.key() != b.key()) {
        return Change::Reset;
    }
    Change::Splice {
        replace_front: first_message,
        insert_front: at,
        append: new.len() - at - kept.len(),
    }
}

struct Source {
    title: String,
    messages: Vec<Message>,
    older: Option<String>,
    seen_activity: Option<DateTime<Utc>>,
    stale: bool,
}

impl Source {
    fn oldest(&self) -> Option<DateTime<Utc>> {
        self.messages.first().and_then(|m| m.sent_at)
    }

    fn merge(&mut self, fresh: Vec<Message>) -> usize {
        let before = self.messages.len();
        let mut by_id: HashMap<MessageId, Message> =
            self.messages.drain(..).map(|m| (m.id.clone(), m)).collect();
        for message in fresh {
            by_id.insert(message.id.clone(), message);
        }
        self.messages = by_id.into_values().collect();
        self.messages
            .sort_by(|a, b| (a.sent_at, &a.id.0).cmp(&(b.sent_at, &b.id.0)));
        self.messages.len() - before
    }
}

fn flatten(messages: Vec<Message>) -> Vec<Message> {
    let mut flat = Vec::with_capacity(messages.len());
    for mut message in messages {
        flat.append(&mut std::mem::take(&mut message.replies));
        flat.push(message);
    }
    flat.retain(|m| m.sent_at.is_some());
    flat
}

#[derive(Default)]
pub struct Timeline {
    sources: HashMap<ConversationId, Source>,
}

impl Timeline {
    pub fn clear(&mut self) {
        self.sources.clear();
    }

    pub fn retain(&mut self, keep: impl Fn(&ConversationId) -> bool) {
        self.sources.retain(|id, _| keep(id));
    }

    pub fn needs_newest(&self, id: &ConversationId, activity: Option<DateTime<Utc>>) -> bool {
        self.sources
            .get(id)
            .is_none_or(|s| s.stale || s.seen_activity != activity)
    }

    pub fn mark_stale(&mut self, id: &ConversationId) {
        if let Some(source) = self.sources.get_mut(id) {
            source.stale = true;
        }
    }

    pub fn add_newest(
        &mut self,
        id: ConversationId,
        title: String,
        activity: Option<DateTime<Utc>>,
        page: MessagesPage,
    ) {
        let fresh = flatten(page.messages);
        let fresh_oldest = fresh.first().and_then(|m| m.sent_at);
        let source = self.sources.entry(id).or_insert_with(|| Source {
            title: String::new(),
            messages: Vec::new(),
            older: page.older.clone(),
            seen_activity: None,
            stale: false,
        });
        let paged_past_it = match (source.oldest(), fresh_oldest) {
            (Some(have), Some(fresh)) => have < fresh,
            _ => false,
        };
        if !paged_past_it {
            source.older = page.older;
        }
        source.merge(fresh);
        source.title = title;
        source.seen_activity = activity;
        source.stale = false;
    }

    pub fn add_older(&mut self, id: &ConversationId, used: &str, page: MessagesPage) {
        let Some(source) = self.sources.get_mut(id) else {
            return;
        };
        if source.older.as_deref() != Some(used) {
            return;
        }
        let added = source.merge(flatten(page.messages));
        source.older = page.older.filter(|next| added > 0 || next != used);
    }

    pub fn holding_back(&self, limit: usize) -> Vec<(ConversationId, String)> {
        let mut candidates: Vec<(&ConversationId, &Source, DateTime<Utc>, &String)> = self
            .sources
            .iter()
            .filter_map(|(id, s)| Some((id, s, s.oldest()?, s.older.as_ref()?)))
            .collect();
        candidates.sort_by_key(|(id, _, oldest, _)| (std::cmp::Reverse(*oldest), (*id).clone()));
        candidates
            .into_iter()
            .take(limit)
            .map(|(id, _, _, cursor)| (id.clone(), cursor.clone()))
            .collect()
    }

    pub fn shows_day(&self, day: NaiveDate) -> bool {
        let Some(horizon) = self.horizon() else {
            return true;
        };
        day.and_hms_opt(0, 0, 0)
            .is_some_and(|start| horizon.with_timezone(&Local).naive_local() <= start)
    }

    fn horizon(&self) -> Option<DateTime<Utc>> {
        self.sources
            .values()
            .filter(|s| s.older.is_some())
            .filter_map(Source::oldest)
            .max()
    }

    pub fn rows(&self) -> Vec<Row> {
        let horizon = self.horizon();
        let mut shown: Vec<(&ConversationId, &Source, &Message)> = self
            .sources
            .iter()
            .flat_map(|(id, s)| s.messages.iter().map(move |m| (id, s, m)))
            .filter(|(_, _, m)| horizon.is_none_or(|h| m.sent_at.is_some_and(|t| t >= h)))
            .collect();
        shown.sort_by(|a, b| (b.2.sent_at, b.0, &b.2.id.0).cmp(&(a.2.sent_at, a.0, &a.2.id.0)));

        let mut rows = Vec::with_capacity(shown.len() + shown.len() / 4);
        let mut day = None;
        let mut conversation = None;
        for (id, source, message) in shown {
            let this_day = message
                .sent_at
                .map(|t| t.with_timezone(&Local).date_naive());
            if this_day != day {
                day = this_day;
                conversation = None;
                if let Some(d) = this_day {
                    rows.push(Row::Day(d));
                }
            }
            if conversation != Some(id) {
                conversation = Some(id);
                rows.push(Row::Conversation {
                    id: id.clone(),
                    title: source.title.clone(),
                    first: message.id.clone(),
                });
            }
            rows.push(Row::Message {
                conversation: id.clone(),
                message: message.clone(),
            });
        }
        rows
    }
}

pub fn first_row_from(rows: &[Row], day: NaiveDate) -> Option<usize> {
    rows.iter()
        .position(|row| matches!(row, Row::Day(d) if *d <= day))
}

pub fn day_of_row(rows: &[Row], index: usize) -> Option<NaiveDate> {
    rows.get(..=index)?.iter().rev().find_map(|row| match row {
        Row::Day(day) => Some(*day),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;
    use snak_chat::Body;

    use super::*;

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, 0, 0)
            .single()
            .expect("valid time")
    }

    fn msg(id: &str, sent: DateTime<Utc>) -> Message {
        Message {
            id: MessageId(id.into()),
            author: "A".into(),
            author_id: None,
            sent_at: Some(sent),
            body: Body::Text(id.into()),
            edited: false,
            reactions: Vec::new(),
            images: Vec::new(),
            replies: Vec::new(),
            pending: false,
            mentions_me: false,
        }
    }

    fn page(messages: Vec<Message>, older: Option<&str>) -> MessagesPage {
        MessagesPage {
            messages,
            older: older.map(str::to_string),
        }
    }

    fn conv(id: &str) -> ConversationId {
        ConversationId(id.into())
    }

    fn local_day(t: DateTime<Utc>) -> NaiveDate {
        t.with_timezone(&Local).date_naive()
    }

    #[test]
    fn a_day_counts_as_shown_once_paging_reaches_its_start() {
        let mut timeline = Timeline::default();
        timeline.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("1", at(10, 12)), msg("2", at(14, 12))], Some("c")),
        );
        assert!(timeline.shows_day(local_day(at(14, 12))));
        assert!(!timeline.shows_day(local_day(at(9, 12))));
        timeline.add_newest(
            conv("a"),
            "A".into(),
            Some(at(14, 13)),
            page(vec![msg("1", at(10, 12)), msg("2", at(14, 12))], None),
        );
        assert!(timeline.shows_day(local_day(at(9, 12))));
    }

    #[test]
    fn jumping_lands_on_the_nearest_day_at_or_before_the_date() {
        let mut timeline = Timeline::default();
        timeline.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("1", at(10, 12)), msg("2", at(14, 12))], None),
        );
        let rows = timeline.rows();
        assert_eq!(first_row_from(&rows, local_day(at(15, 12))), Some(0));
        let tenth = first_row_from(&rows, local_day(at(12, 12))).expect("an earlier day");
        assert!(matches!(rows[tenth], Row::Day(d) if d == local_day(at(10, 12))));
        assert_eq!(first_row_from(&rows, local_day(at(9, 12))), None);
        assert_eq!(day_of_row(&rows, tenth + 2), Some(local_day(at(10, 12))));
        assert_eq!(day_of_row(&rows, 2), Some(local_day(at(14, 12))));
    }

    fn message_ids(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .filter_map(|r| match r {
                Row::Message { message, .. } => Some(message.id.0.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn rows_run_newest_to_oldest_across_conversations() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("a1", at(10, 12)), msg("a2", at(12, 12))], None),
        );
        t.add_newest(
            conv("b"),
            "B".into(),
            None,
            page(vec![msg("b1", at(11, 12))], None),
        );
        assert_eq!(message_ids(&t.rows()), ["a2", "b1", "a1"]);
    }

    #[test]
    fn messages_older_than_a_busier_conversations_loaded_page_wait_for_paging() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("quiet"),
            "Q".into(),
            None,
            page(
                vec![msg("q-old", at(1, 12)), msg("q-new", at(15, 12))],
                Some("q-cursor"),
            ),
        );
        t.add_newest(
            conv("busy"),
            "B".into(),
            None,
            page(
                vec![msg("b1", at(14, 12)), msg("b2", at(15, 13))],
                Some("b-cursor"),
            ),
        );
        assert_eq!(message_ids(&t.rows()), ["b2", "q-new", "b1"]);
        assert_eq!(t.holding_back(1), [(conv("busy"), "b-cursor".to_string())]);
    }

    #[test]
    fn paging_the_busier_conversation_moves_the_horizon_back() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("quiet"),
            "Q".into(),
            None,
            page(vec![msg("q-old", at(1, 12))], Some("q-cursor")),
        );
        t.add_newest(
            conv("busy"),
            "B".into(),
            None,
            page(vec![msg("b2", at(15, 12))], Some("b-cursor")),
        );
        assert_eq!(message_ids(&t.rows()), ["b2"]);
        t.add_older(
            &conv("busy"),
            "b-cursor",
            page(vec![msg("b1", at(2, 12))], None),
        );
        assert_eq!(message_ids(&t.rows()), ["b2", "b1", "q-old"]);
    }

    #[test]
    fn a_refreshed_newest_page_keeps_older_pages_and_their_cursor() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("a2", at(10, 12))], Some("first")),
        );
        t.add_older(
            &conv("a"),
            "first",
            page(vec![msg("a1", at(9, 12))], Some("second")),
        );
        t.add_newest(
            conv("a"),
            "A".into(),
            Some(at(11, 12)),
            page(
                vec![msg("a2", at(10, 12)), msg("a3", at(11, 12))],
                Some("first"),
            ),
        );
        assert_eq!(message_ids(&t.rows()), ["a3", "a2", "a1"]);
        assert_eq!(t.holding_back(1), [(conv("a"), "second".to_string())]);
    }

    #[test]
    fn a_page_for_a_cursor_already_replaced_is_dropped() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("a2", at(10, 12))], Some("now")),
        );
        t.add_older(&conv("a"), "before", page(vec![msg("a1", at(9, 12))], None));
        assert_eq!(message_ids(&t.rows()), ["a2"]);
    }

    #[test]
    fn a_page_that_adds_nothing_and_repeats_its_cursor_ends_paging() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("a1", at(10, 12))], Some("same")),
        );
        t.add_older(
            &conv("a"),
            "same",
            page(vec![msg("a1", at(10, 12))], Some("same")),
        );
        assert!(t.holding_back(4).is_empty());
    }

    #[test]
    fn replies_show_as_their_own_rows() {
        let mut post = msg("post", at(10, 12));
        post.replies = vec![msg("reply", at(10, 13))];
        let mut t = Timeline::default();
        t.add_newest(conv("a"), "A".into(), None, page(vec![post], None));
        assert_eq!(message_ids(&t.rows()), ["reply", "post"]);
    }

    #[test]
    fn a_conversation_heading_repeats_after_another_conversation_interrupts() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("a1", at(10, 12)), msg("a2", at(10, 14))], None),
        );
        t.add_newest(
            conv("b"),
            "B".into(),
            None,
            page(vec![msg("b1", at(10, 13))], None),
        );
        let headings = t
            .rows()
            .iter()
            .filter(|r| matches!(r, Row::Conversation { .. }))
            .count();
        assert_eq!(headings, 3);
    }

    #[test]
    fn dropping_a_conversation_also_drops_the_horizon_it_held() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("quiet"),
            "Q".into(),
            None,
            page(vec![msg("q1", at(1, 12))], None),
        );
        t.add_newest(
            conv("busy"),
            "B".into(),
            None,
            page(vec![msg("b1", at(15, 12))], Some("c")),
        );
        assert_eq!(message_ids(&t.rows()), ["b1"]);
        t.retain(|id| id != &conv("busy"));
        assert_eq!(message_ids(&t.rows()), ["q1"]);
    }

    #[test]
    fn stale_or_moved_conversations_need_their_newest_page() {
        let mut t = Timeline::default();
        assert!(t.needs_newest(&conv("a"), None));
        t.add_newest(conv("a"), "A".into(), Some(at(10, 12)), page(vec![], None));
        assert!(!t.needs_newest(&conv("a"), Some(at(10, 12))));
        assert!(t.needs_newest(&conv("a"), Some(at(10, 13))));
        t.mark_stale(&conv("a"));
        assert!(t.needs_newest(&conv("a"), Some(at(10, 12))));
    }

    #[test]
    fn older_rows_splice_in_front_and_new_rows_append() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("a2", at(10, 14))], Some("c")),
        );
        let old = t.rows();
        t.add_older(&conv("a"), "c", page(vec![msg("a1", at(10, 12))], None));
        t.add_newest(
            conv("a"),
            "A".into(),
            Some(at(10, 15)),
            page(vec![msg("a2", at(10, 14)), msg("a3", at(10, 15))], None),
        );
        let new = t.rows();
        assert_eq!(
            change(&old, &new),
            Change::Splice {
                replace_front: 2,
                insert_front: 3,
                append: 1
            }
        );
    }

    #[test]
    fn a_message_landing_in_the_middle_resets_the_list() {
        let mut t = Timeline::default();
        t.add_newest(
            conv("a"),
            "A".into(),
            None,
            page(vec![msg("a1", at(10, 12)), msg("a2", at(10, 14))], None),
        );
        let old = t.rows();
        t.add_newest(
            conv("b"),
            "B".into(),
            None,
            page(vec![msg("b1", at(10, 13))], None),
        );
        assert_eq!(change(&old, &t.rows()), Change::Reset);
    }
}
