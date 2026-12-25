// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Cards from bots, Workflows and connectors. Teams sends them as a
//! `<URIObject type="SWIFT.1">` whose `<Swift b64="…">` child (or, from some
//! senders, an escaped JSON text child) holds the activity with its
//! attachments; the text around it is only "Card - access it on
//! https://go.skype.com/cards.unsupported". Everything in a card is written
//! by someone else, so it comes out as escaped text, never markup.

use base64::Engine as _;
use serde_json::Value;

/// A card bigger than this is not decoded.
const MAX_ENCODED_LEN: usize = 512 * 1024;
/// Containers nest; past this depth the rest is skipped.
const MAX_DEPTH: usize = 12;
/// Lines kept from one message, so a huge card can't flood the view.
const MAX_LINES: usize = 40;
/// Characters kept from one card text.
const MAX_TEXT_LEN: usize = 2000;

const ADAPTIVE: &str = "application/vnd.microsoft.card.adaptive";
const HERO: &str = "application/vnd.microsoft.card.hero";
const THUMBNAIL: &str = "application/vnd.microsoft.card.thumbnail";
const CONNECTOR: &str = "application/vnd.microsoft.teams.card.o365connector";
const CONNECTOR_ALIAS: &str = "application/vnd.microsoft.card.o365connector";

/// Whether the message content is a card wrapper rather than written text.
pub fn is_card(content: &str) -> bool {
    content.to_ascii_lowercase().contains("<uriobject")
        && content.to_ascii_lowercase().contains("swift.1")
}

/// The card's text as sanitised HTML, or `None` if there is no readable
/// text in it (or it isn't a card).
pub fn to_html(content: &str) -> Option<String> {
    let activity = decode(content)?;
    let mut out = Lines::default();
    for attachment in activity.get("attachments")?.as_array()? {
        let Some(card) = attachment.get("content") else {
            continue;
        };
        let card = match card {
            Value::String(s) => match serde_json::from_str(s) {
                Ok(card) => card,
                Err(_) => continue,
            },
            other => other.clone(),
        };
        match attachment.get("contentType").and_then(Value::as_str) {
            Some(ADAPTIVE) => adaptive(&card, &mut out),
            Some(HERO | THUMBNAIL) => hero(&card, &mut out),
            Some(CONNECTOR | CONNECTOR_ALIAS) => connector(&card, &mut out),
            _ => {}
        }
    }
    out.finish()
}

fn decode(content: &str) -> Option<Value> {
    if !is_card(content) || content.len() > MAX_ENCODED_LEN {
        return None;
    }
    let lower = content.to_ascii_lowercase();
    if let Some(swift) = lower.find("<swift") {
        let tag_end = swift + lower[swift..].find('>')?;
        let tag = &content[swift..tag_end];
        let b64 = attribute(tag, "b64")?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .ok()?;
        return serde_json::from_slice(&bytes).ok();
    }
    let open = lower.find("<uriobject")?;
    let body_start = open + lower[open..].find('>')? + 1;
    let body_end = body_start
        + lower[body_start..]
            .find('<')
            .unwrap_or(lower.len() - body_start);
    let text = html_escape::decode_html_entities(&content[body_start..body_end]);
    text.trim_start()
        .starts_with('{')
        .then(|| serde_json::from_str(text.trim()).ok())
        .flatten()
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=\"");
    let start = lower.find(&needle)? + needle.len();
    let end = tag[start..].find('"')?;
    Some(&tag[start..start + end])
}

fn adaptive(card: &Value, out: &mut Lines) {
    if let Some(items) = card.get("body").and_then(Value::as_array) {
        for item in items {
            element(item, out, 0);
        }
    }
    actions(card.get("actions"), out);
}

fn element(item: &Value, out: &mut Lines, depth: usize) {
    if depth > MAX_DEPTH || out.full() {
        return;
    }
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "TextBlock" => {
            let heading = matches!(
                item.get("weight").and_then(Value::as_str),
                Some(w) if w.eq_ignore_ascii_case("bolder")
            ) || matches!(
                item.get("size").and_then(Value::as_str),
                Some(s) if s.eq_ignore_ascii_case("large") || s.eq_ignore_ascii_case("extralarge")
            );
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                out.text(text, heading);
            }
        }
        "RichTextBlock" => {
            let text: String = item
                .get("inlines")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|i| i.as_str().or_else(|| i.get("text").and_then(Value::as_str)))
                .collect();
            out.text(&text, false);
        }
        "FactSet" => {
            for fact in item
                .get("facts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                out.fact(
                    fact.get("title").and_then(Value::as_str).unwrap_or(""),
                    fact.get("value").and_then(Value::as_str).unwrap_or(""),
                );
            }
        }
        "ActionSet" => actions(item.get("actions"), out),
        _ => {}
    }
    for key in ["items", "columns", "rows", "cells"] {
        for child in item
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            element(child, out, depth + 1);
        }
    }
}

fn actions(actions: Option<&Value>, out: &mut Lines) {
    for action in actions.and_then(Value::as_array).into_iter().flatten() {
        if action.get("type").and_then(Value::as_str) == Some("Action.OpenUrl") {
            out.link(
                action.get("title").and_then(Value::as_str).unwrap_or(""),
                action.get("url").and_then(Value::as_str).unwrap_or(""),
            );
        }
    }
}

fn hero(card: &Value, out: &mut Lines) {
    let field = |k| card.get(k).and_then(Value::as_str);
    if let Some(title) = field("title") {
        out.text(title, true);
    }
    for key in ["subtitle", "text"] {
        if let Some(text) = field(key) {
            out.text(text, false);
        }
    }
    for button in card
        .get("buttons")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if button.get("type").and_then(Value::as_str) == Some("openUrl") {
            out.link(
                button.get("title").and_then(Value::as_str).unwrap_or(""),
                button.get("value").and_then(Value::as_str).unwrap_or(""),
            );
        }
    }
}

fn connector(card: &Value, out: &mut Lines) {
    let field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    if let Some(title) = field(card, "title").or_else(|| field(card, "summary")) {
        out.text(&title, true);
    }
    if let Some(text) = field(card, "text") {
        out.text(&text, false);
    }
    for section in card
        .get("sections")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(title) = field(section, "activityTitle").or_else(|| field(section, "title")) {
            out.text(&title, true);
        }
        for key in ["activitySubtitle", "activityText", "text"] {
            if let Some(text) = field(section, key) {
                out.text(&text, false);
            }
        }
        for fact in section
            .get("facts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            out.fact(
                fact.get("name").and_then(Value::as_str).unwrap_or(""),
                fact.get("value").and_then(Value::as_str).unwrap_or(""),
            );
        }
    }
    for action in card
        .get("potentialAction")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let url = action
            .get("targets")
            .and_then(Value::as_array)
            .and_then(|t| t.first())
            .and_then(|t| t.get("uri"))
            .and_then(Value::as_str);
        if let Some(url) = url {
            out.link(
                action.get("name").and_then(Value::as_str).unwrap_or(""),
                url,
            );
        }
    }
}

#[derive(Default)]
struct Lines {
    html: Vec<String>,
}

impl Lines {
    fn full(&self) -> bool {
        self.html.len() >= MAX_LINES
    }

    fn push(&mut self, line: String) {
        if !self.full() {
            self.html.push(line);
        }
    }

    fn text(&mut self, text: &str, heading: bool) {
        for line in clean(text).lines().filter(|l| !l.trim().is_empty()) {
            let line = html_escape::encode_text(line.trim());
            self.push(if heading {
                format!("<p><b>{line}</b></p>")
            } else {
                format!("<p>{line}</p>")
            });
        }
    }

    fn fact(&mut self, name: &str, value: &str) {
        let (name, value) = (clean(name), clean(value));
        if name.trim().is_empty() && value.trim().is_empty() {
            return;
        }
        let value = html_escape::encode_text(value.trim()).replace('\n', "<br>");
        self.push(if name.trim().is_empty() {
            format!("<p>{value}</p>")
        } else {
            format!(
                "<p><b>{}:</b> {value}</p>",
                html_escape::encode_text(name.trim())
            )
        });
    }

    fn link(&mut self, title: &str, url: &str) {
        let url = url.trim();
        let web = url
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
            || url
                .get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("http://"));
        if !web {
            return;
        }
        let title = clean(title);
        let title = if title.trim().is_empty() {
            url
        } else {
            title.trim()
        };
        self.push(format!(
            "<p><a href=\"{}\">{}</a></p>",
            html_escape::encode_double_quoted_attribute(url),
            html_escape::encode_text(title)
        ));
    }

    fn finish(self) -> Option<String> {
        (!self.html.is_empty()).then(|| self.html.concat())
    }
}

/// Card text is Markdown-ish and sometimes carries HTML; keep the words.
fn clean(text: &str) -> String {
    let text: String = text.chars().take(MAX_TEXT_LEN).collect();
    let text = if text.contains('<') {
        crate::html::to_text(&text)
    } else {
        text
    };
    text.replace("**", "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wrap(activity: &Value) -> String {
        let b64 = base64::engine::general_purpose::STANDARD.encode(activity.to_string());
        format!(
            "<URIObject type=\"SWIFT.1\" url_thumbnail=\"\"><Title>Card</Title>\
             <Description>Card - access it on https://go.skype.com/cards.unsupported.</Description>\
             <Swift b64=\"{b64}\"></Swift></URIObject>"
        )
    }

    fn adaptive_card(body: Value) -> Value {
        json!({"type": "message", "attachments": [{
            "contentType": ADAPTIVE,
            "content": {"type": "AdaptiveCard", "body": body}
        }]})
    }

    #[test]
    fn workflow_card_shows_its_text_instead_of_the_unsupported_notice() {
        let content = wrap(&adaptive_card(json!([
            {"type": "TextBlock", "text": "Build failed", "weight": "Bolder"},
            {"type": "TextBlock", "text": "main at 1c7b818"}
        ])));
        assert_eq!(
            to_html(&content).as_deref(),
            Some("<p><b>Build failed</b></p><p>main at 1c7b818</p>")
        );
    }

    #[test]
    fn facts_and_nested_containers_are_read() {
        let content = wrap(&adaptive_card(json!([{
            "type": "Container",
            "items": [{"type": "ColumnSet", "columns": [{"type": "Column", "items": [
                {"type": "FactSet", "facts": [{"title": "Owner", "value": "Maja"}]}
            ]}]}]
        }])));
        assert_eq!(
            to_html(&content).as_deref(),
            Some("<p><b>Owner:</b> Maja</p>")
        );
    }

    #[test]
    fn card_text_is_escaped_not_rendered() {
        let content = wrap(&adaptive_card(json!([
            {"type": "TextBlock", "text": "a < b & <script>x</script>"}
        ])));
        let html = to_html(&content).unwrap_or_default();
        assert!(!html.contains("<script"), "{html}");
    }

    #[test]
    fn only_web_links_become_links() {
        let card = json!({"type": "message", "attachments": [{
            "contentType": ADAPTIVE,
            "content": {"type": "AdaptiveCard", "body": [], "actions": [
                {"type": "Action.OpenUrl", "title": "Open run", "url": "https://example.com/run?a=1&b=\"2\""},
                {"type": "Action.OpenUrl", "title": "Nope", "url": "javascript:alert(1)"}
            ]}
        }]});
        assert_eq!(
            to_html(&wrap(&card)).as_deref(),
            Some("<p><a href=\"https://example.com/run?a=1&amp;b=&quot;2&quot;\">Open run</a></p>")
        );
    }

    #[test]
    fn hero_and_connector_cards_are_read() {
        let card = json!({"attachments": [
            {"contentType": HERO, "content": {"title": "Hero", "text": "Body"}},
            {"contentType": CONNECTOR, "content": {"summary": "Alert", "sections": [
                {"activityTitle": "Disk", "facts": [{"name": "Host", "value": "db1"}]}
            ]}}
        ]});
        assert_eq!(
            to_html(&wrap(&card)).as_deref(),
            Some(
                "<p><b>Hero</b></p><p>Body</p><p><b>Alert</b></p><p><b>Disk</b></p><p><b>Host:</b> db1</p>"
            )
        );
    }

    #[test]
    fn escaped_json_child_is_read_too() {
        let activity = adaptive_card(json!([{"type": "TextBlock", "text": "Hi"}]));
        let content = format!(
            "<URIObject type=\"SWIFT.1\" fromCDL=\"true\">{}</URIObject>",
            html_escape::encode_text(&activity.to_string())
        );
        assert_eq!(to_html(&content).as_deref(), Some("<p>Hi</p>"));
    }

    #[test]
    fn huge_cards_stop_at_the_line_limit() {
        let blocks: Vec<Value> = (0..500)
            .map(|i| json!({"type": "TextBlock", "text": format!("line {i}")}))
            .collect();
        let html = to_html(&wrap(&adaptive_card(Value::Array(blocks)))).unwrap_or_default();
        assert_eq!(html.matches("<p>").count(), MAX_LINES);
    }

    #[test]
    fn plain_messages_and_broken_cards_are_not_cards() {
        assert_eq!(to_html("<p>hello</p>"), None);
        assert_eq!(
            to_html("<URIObject type=\"SWIFT.1\"><Swift b64=\"not base64!\"></Swift></URIObject>"),
            None
        );
    }
}
