// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Meetings: the calendar view the Teams web client fills its calendar
//! from, and the meeting details Teams puts in a meeting's call events.

use std::collections::HashSet;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use snak_chat::Meeting;

/// Hosts a Teams join link can point at; any other link is dropped, so a
/// calendar entry can't send the user somewhere else.
const JOIN_HOSTS: [&str; 5] = [
    "teams.microsoft.com",
    "teams.cloud.microsoft",
    "teams.live.com",
    "gov.teams.microsoft.us",
    "dod.teams.microsoft.us",
];

/// Times in call events: month first, as the service writes them.
const EVENT_TIME: &str = "%m/%d/%Y %H:%M:%S";
const EVENT_TIME_WITH_OFFSET: &str = "%m/%d/%Y %H:%M:%S %:z";
const CALENDAR_NAIVE_TIME: &str = "%Y-%m-%dT%H:%M:%S%.f";
/// The `meetingType` of a recurring series; its call events say which
/// occurrence they belong to in `instanceDetails`.
const RECURRING: &str = "Recurring";

/// The meetings in a calendar view response that haven't ended by `now`,
/// soonest first. Cancelled and all-day entries are left out: neither is
/// something to join.
pub(crate) fn parse_calendar_view(body: &Value, now: DateTime<Utc>) -> Vec<Meeting> {
    let entries = body.get("value").unwrap_or(body);
    let mut meetings: Vec<Meeting> = entries
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| !flag(entry, "isCancelled"))
        .filter(|entry| !flag(entry, "isAllDayEvent") && !flag(entry, "isAllDay"))
        .filter_map(calendar_entry)
        .filter(|meeting| !meeting.has_ended(now))
        .collect();
    meetings.sort_by_key(|m| (m.starts_at, m.ends_at));
    let mut seen = HashSet::new();
    meetings.retain(|m| seen.insert((m.id.clone(), m.starts_at)));
    meetings
}

fn calendar_entry(entry: &Value) -> Option<Meeting> {
    let starts_at = calendar_time(entry, "startTime")?;
    let ends_at = calendar_time(entry, "endTime")?;
    Some(Meeting {
        id: text(entry, "objectId").or_else(|| text(entry, "id"))?,
        title: text(entry, "subject").unwrap_or_default(),
        starts_at,
        ends_at: Some(ends_at.max(starts_at)),
        join_url: text(entry, "skypeTeamsMeetingUrl")
            .or_else(|| text(entry, "joinUrl"))
            .and_then(|url| teams_join_url(&url)),
        calendar_key: ["iCalUId", "iCalUid", "iCalUID"]
            .into_iter()
            .find_map(|key| text(entry, key)),
        series_times: false,
    })
}

/// The join link if it is an `https://` link to Teams itself.
pub(crate) fn teams_join_url(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && JOIN_HOSTS.contains(&host.as_str()))
    .then(|| url.to_string())
}

/// A card for a call event that carries meeting details, while the
/// meeting is on. `None` for ordinary calls, for events after the meeting
/// ended, and for details without a usable start. An end at or before the
/// start, as an ad hoc meeting sends, means the end is unknown.
pub(crate) fn meeting_from_call_event(id: &str, content: &str) -> Option<Meeting> {
    if content.contains("<ended/>") {
        return None;
    }
    let details = element(content, "meetingDetails")?;
    let instance = element(details, "instanceDetails");
    let field = |name: &str| {
        element(instance.unwrap_or(details), name)
            .map(|v| html_escape::decode_html_entities(v.trim()).into_owned())
            .filter(|v| !v.is_empty())
    };
    let starts_at = field("startTime").and_then(|t| event_time(&t))?;
    let ends_at = field("endTime")
        .and_then(|t| event_time(&t))
        .filter(|end| *end > starts_at);
    Some(Meeting {
        id: id.to_string(),
        title: field("subject").unwrap_or_default(),
        starts_at,
        ends_at,
        join_url: None,
        calendar_key: match instance {
            Some(instance) => element(instance, "iCalUid"),
            None => element(details, "iCalUid"),
        }
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string),
        series_times: instance.is_none()
            && element(details, "meetingType")
                .is_some_and(|t| t.trim().eq_ignore_ascii_case(RECURRING)),
    })
}

/// Whether a call event closes a meeting rather than a plain call.
pub(crate) fn is_meeting_end(content: &str) -> bool {
    content.contains("<ended/>") && element(content, "meetingDetails").is_some()
}

/// The inner text of the first `<name>` element.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    Some(&xml[start..end])
}

fn event_time(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_str(raw, EVENT_TIME_WITH_OFFSET)
        .map(|t| t.with_timezone(&Utc))
        .or_else(|_| NaiveDateTime::parse_from_str(raw, EVENT_TIME).map(|t| t.and_utc()))
        .ok()
}

fn calendar_time(entry: &Value, key: &str) -> Option<DateTime<Utc>> {
    let raw = entry.get(key)?.as_str()?;
    DateTime::parse_from_rfc3339(raw)
        .map(|t| t.with_timezone(&Utc))
        .or_else(|_| NaiveDateTime::parse_from_str(raw, CALENDAR_NAIVE_TIME).map(|t| t.and_utc()))
        .ok()
}

fn text(entry: &Value, key: &str) -> Option<String> {
    entry
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn flag(entry: &Value, key: &str) -> bool {
    entry.get(key).and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn at(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 14, h, m, 0).unwrap()
    }

    #[test]
    fn calendar_entries_become_meetings_soonest_first() {
        let body = json!({ "value": [
            {
                "objectId": "b",
                "subject": "Later",
                "startTime": "2026-03-14T15:00:00Z",
                "endTime": "2026-03-14T15:30:00Z",
            },
            {
                "objectId": "a",
                "subject": "Sooner",
                "startTime": "2026-03-14T13:00:00.0000000",
                "endTime": "2026-03-14T13:30:00.0000000",
                "isOnlineMeeting": true,
                "skypeTeamsMeetingUrl": "https://teams.microsoft.com/l/meetup-join/19%3ameeting_x%40thread.v2/0",
            },
        ]});
        let meetings = parse_calendar_view(&body, at(12, 0));
        assert_eq!(
            meetings
                .iter()
                .map(|m| m.title.as_str())
                .collect::<Vec<_>>(),
            ["Sooner", "Later"]
        );
        assert_eq!(meetings[0].starts_at, at(13, 0));
        assert_eq!(
            meetings[0].join_url.as_deref(),
            Some("https://teams.microsoft.com/l/meetup-join/19%3ameeting_x%40thread.v2/0")
        );
        assert_eq!(meetings[1].join_url, None);
    }

    #[test]
    fn ended_cancelled_and_all_day_entries_are_left_out() {
        let entry = |id: &str, start: &str, end: &str, extra: Value| {
            let mut e = json!({ "objectId": id, "startTime": start, "endTime": end });
            if let (Some(e), Value::Object(extra)) = (e.as_object_mut(), extra) {
                e.extend(extra);
            }
            e
        };
        let body = json!([
            entry(
                "ended",
                "2026-03-14T10:00:00Z",
                "2026-03-14T11:00:00Z",
                json!({})
            ),
            entry(
                "live",
                "2026-03-14T11:30:00Z",
                "2026-03-14T12:30:00Z",
                json!({})
            ),
            entry(
                "cancelled",
                "2026-03-14T13:00:00Z",
                "2026-03-14T14:00:00Z",
                json!({ "isCancelled": true })
            ),
            entry(
                "all-day",
                "2026-03-14T00:00:00Z",
                "2026-03-15T00:00:00Z",
                json!({ "isAllDayEvent": true })
            ),
        ]);
        let ids: Vec<String> = parse_calendar_view(&body, at(12, 0))
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["live"]);
    }

    #[test]
    fn entries_without_times_or_an_id_are_skipped_not_fatal() {
        let body = json!({ "value": [
            { "objectId": "no-times" },
            { "startTime": "2026-03-14T13:00:00Z", "endTime": "2026-03-14T14:00:00Z" },
            { "objectId": "bad", "startTime": "soon", "endTime": "later" },
            "not an object",
            { "id": "ok", "startTime": "2026-03-14T13:00:00Z", "endTime": "2026-03-14T14:00:00Z" },
        ]});
        let meetings = parse_calendar_view(&body, at(12, 0));
        assert_eq!(meetings.len(), 1);
        assert_eq!(meetings[0].id, "ok");
        assert_eq!(meetings[0].display_title(), "Meeting");
    }

    #[test]
    fn join_links_must_be_https_to_teams() {
        assert!(teams_join_url("https://teams.microsoft.com/l/meetup-join/x").is_some());
        assert!(teams_join_url("https://teams.cloud.microsoft/meet/123?p=abc").is_some());
        for bad in [
            "http://teams.microsoft.com/l/meetup-join/x",
            "https://teams.microsoft.com.evil.example/l/meetup-join/x",
            "https://evil.example/?teams.microsoft.com",
            "https://user@teams.microsoft.com/l/meetup-join/x",
            "https://teams.microsoft.com:8443/l/meetup-join/x",
            "msteams:/l/meetup-join/x",
            "file:///tmp/x",
            "not a url",
        ] {
            assert_eq!(teams_join_url(bad), None, "{bad}");
        }
    }

    const STARTED: &str = "<partlist alt =\"\"></partlist><meetingDetails><meetingDetails>\
        <organizerUpn>organizer@example.com</organizerUpn><meetingType>Scheduled</meetingType>\
        <startTime>03/14/2026 09:00:00</startTime><endTime>03/14/2026 09:30:00</endTime>\
        <iCalUid>uid</iCalUid></meetingDetails></meetingDetails>\
        <callEventType>callStarted</callEventType><callId>call</callId>";

    #[test]
    fn a_started_meeting_call_becomes_a_card() {
        let meeting = meeting_from_call_event("m1", STARTED).expect("a meeting");
        assert_eq!(meeting.id, "m1");
        assert_eq!(meeting.starts_at, at(9, 0));
        assert_eq!(meeting.ends_at, Some(at(9, 30)));
        assert_eq!(meeting.calendar_key.as_deref(), Some("uid"));
        assert_eq!(meeting.display_title(), "Meeting");
        assert_eq!(meeting.join_url, None);
    }

    #[test]
    fn the_occurrence_wins_over_the_series_and_carries_the_subject() {
        let content = "<meetingDetails><meetingDetails>\
            <startTime>01/05/2026 08:00:00</startTime><endTime>01/05/2026 08:15:00</endTime>\
            <iCalUid>series-uid</iCalUid>\
            <instanceDetails><iCalUid>occurrence-uid</iCalUid>\
            <startTime>03/14/2026 10:00:00 +01:00</startTime>\
            <endTime>03/14/2026 10:15:00 +01:00</endTime>\
            <subject>Standup &amp; review</subject><type>occurrence</type></instanceDetails>\
            </meetingDetails></meetingDetails><callEventType>callStarted</callEventType>";
        let meeting = meeting_from_call_event("m2", content).expect("a meeting");
        assert_eq!(meeting.starts_at, at(9, 0));
        assert_eq!(meeting.ends_at, Some(at(9, 15)));
        assert_eq!(meeting.calendar_key.as_deref(), Some("occurrence-uid"));
        assert_eq!(meeting.title, "Standup & review");
    }

    #[test]
    fn an_ad_hoc_meeting_has_an_unknown_end_not_an_ended_one() {
        let content = "<meetingDetails><meetingDetails><meetingType>MeetNow</meetingType>\
            <startTime>03/14/2026 09:00:00</startTime><endTime>03/14/2026 09:00:00</endTime>\
            </meetingDetails></meetingDetails><callEventType>callStarted</callEventType>";
        let meeting = meeting_from_call_event("m3", content).expect("a meeting");
        assert_eq!(meeting.ends_at, None);
        assert!(!meeting.has_ended(at(12, 0)));
    }

    #[test]
    fn a_calendar_entry_keeps_its_ical_uid_to_match_cards_by() {
        let body = json!([{
            "objectId": "a",
            "iCalUId": "uid-1",
            "startTime": "2026-03-14T13:00:00Z",
            "endTime": "2026-03-14T13:30:00Z",
            "skypeTeamsMeetingUrl": "https://teams.microsoft.com/l/meetup-join/x",
        }]);
        let entry = parse_calendar_view(&body, at(12, 0)).remove(0);
        assert_eq!(entry.calendar_key.as_deref(), Some("uid-1"));
        let card = meeting_from_call_event(
            "m",
            "<meetingDetails><meetingDetails><iCalUid>uid-1</iCalUid>\
             <startTime>03/14/2026 13:00:00</startTime><endTime>03/14/2026 13:00:00</endTime>\
             </meetingDetails></meetingDetails>",
        )
        .expect("a card");
        assert_eq!(
            card.join_url_from(&[entry]),
            Some("https://teams.microsoft.com/l/meetup-join/x")
        );
    }

    #[test]
    fn repeated_entries_are_dropped_even_when_not_next_to_each_other() {
        let entry = |id: &str, start: &str, end: &str| json!({ "objectId": id, "startTime": start, "endTime": end });
        let body = json!([
            entry("a", "2026-03-14T13:00:00Z", "2026-03-14T14:00:00Z"),
            entry("b", "2026-03-14T13:00:00Z", "2026-03-14T13:30:00Z"),
            entry("a", "2026-03-14T13:00:00Z", "2026-03-14T14:00:00Z"),
            entry("a", "2026-03-15T13:00:00Z", "2026-03-15T14:00:00Z"),
        ]);
        let ids: Vec<String> = parse_calendar_view(&body, at(12, 0))
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["b", "a", "a"]);
    }

    #[test]
    fn an_occurrence_without_its_own_ical_uid_gets_no_key_not_the_series_one() {
        let content = "<meetingDetails><meetingDetails><meetingType>Recurring</meetingType>\
            <iCalUid>series-uid</iCalUid>\
            <instanceDetails><startTime>03/14/2026 10:00:00 +00:00</startTime>\
            <endTime>03/14/2026 10:15:00 +00:00</endTime></instanceDetails>\
            </meetingDetails></meetingDetails>";
        let meeting = meeting_from_call_event("m", content).expect("a card");
        assert_eq!(meeting.calendar_key, None);
        assert!(!meeting.series_times);
    }

    #[test]
    fn a_recurring_event_without_its_occurrence_has_series_times() {
        let series = "<meetingDetails><meetingDetails><meetingType>Recurring</meetingType>\
            <startTime>01/05/2026 08:00:00</startTime><endTime>01/05/2026 08:15:00</endTime>\
            <iCalUid>series-uid</iCalUid></meetingDetails></meetingDetails>";
        let card = meeting_from_call_event("m", series).expect("a card");
        assert!(card.series_times);
        assert!(!card.has_ended(at(12, 0)));
        let with_occurrence = series.replace(
            "</meetingDetails></meetingDetails>",
            "<instanceDetails><startTime>03/14/2026 08:00:00 +00:00</startTime>\
             <endTime>03/14/2026 08:15:00 +00:00</endTime></instanceDetails>\
             </meetingDetails></meetingDetails>",
        );
        let card = meeting_from_call_event("m", &with_occurrence).expect("a card");
        assert!(!card.series_times);
        assert!(
            !meeting_from_call_event("m", STARTED)
                .expect("a card")
                .series_times
        );
    }

    #[test]
    fn ended_meetings_and_plain_calls_are_not_cards() {
        let ended = format!("<ended/>{STARTED}");
        assert_eq!(meeting_from_call_event("m", &ended), None);
        assert!(is_meeting_end(&ended));
        let plain = "<ended/><partlist alt=\"\"></partlist>";
        assert_eq!(meeting_from_call_event("m", plain), None);
        assert!(!is_meeting_end(plain));
    }
}
