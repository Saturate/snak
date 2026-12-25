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
/// Lines kept from one fact's value.
const MAX_FACT_LINES: usize = 5;
/// Longer links are dropped.
const MAX_URL_LEN: usize = 2048;
/// A link shown by its address is cut to this many characters.
const MAX_LINK_TEXT: usize = 80;

const ADAPTIVE: &str = "application/vnd.microsoft.card.adaptive";
const HERO: &str = "application/vnd.microsoft.card.hero";
const THUMBNAIL: &str = "application/vnd.microsoft.card.thumbnail";
const CONNECTOR: &str = "application/vnd.microsoft.teams.card.o365connector";
const CONNECTOR_ALIAS: &str = "application/vnd.microsoft.card.o365connector";

/// Whether the message content is a card wrapper rather than written text.
pub fn is_card(content: &str) -> bool {
    content.len() <= MAX_ENCODED_LEN && card_tag(&content.to_ascii_lowercase()).is_some()
}

/// Where the `<uriobject type="swift.1" …>` open tag ends, in lowercased
/// content.
fn card_tag(lower: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(at) = lower[from..].find("<uriobject") {
        let open = from + at;
        let end = open + lower[open..].find('>')?;
        let tag = &lower[open..end];
        if tag.contains("type=\"swift.1\"") || tag.contains("type='swift.1'") {
            return Some(end + 1);
        }
        from = end;
    }
    None
}

/// The card's text as sanitised HTML, or `None` if there is no readable
/// text in it (or it isn't a card).
pub fn to_html(content: &str) -> Option<String> {
    let activity = decode(content)?;
    let mut out = Lines::default();
    let mut fallback = None;
    for attachment in activity
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if out.full() {
            break;
        }
        let Some(card) = attachment.get("content") else {
            continue;
        };
        let parsed;
        let card = match card {
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(card) => {
                    parsed = card;
                    &parsed
                }
                Err(_) => continue,
            },
            other => other,
        };
        if fallback.is_none() {
            fallback = card
                .get("fallbackText")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        match attachment.get("contentType").and_then(Value::as_str) {
            Some(ADAPTIVE) => adaptive(card, &mut out, 0),
            Some(HERO | THUMBNAIL) => hero(card, &mut out),
            Some(CONNECTOR | CONNECTOR_ALIAS) => connector(card, &mut out),
            _ => {}
        }
    }
    if out.is_empty() {
        let text = fallback.or_else(|| {
            ["text", "summary"]
                .into_iter()
                .find_map(|k| activity.get(k).and_then(Value::as_str))
                .map(str::to_owned)
        });
        if let Some(text) = text {
            out.text(&text, false);
        }
    }
    out.finish()
}

fn decode(content: &str) -> Option<Value> {
    if content.len() > MAX_ENCODED_LEN {
        return None;
    }
    let lower = content.to_ascii_lowercase();
    let body_start = card_tag(&lower)?;
    let body_end = lower[body_start..]
        .find("</uriobject")
        .map_or(lower.len(), |at| body_start + at);
    let (body, lower_body) = (&content[body_start..body_end], &lower[body_start..body_end]);
    from_swift(body, lower_body).or_else(|| from_json_text(body))
}

fn from_swift(body: &str, lower: &str) -> Option<Value> {
    let swift = lower.find("<swift")?;
    let tag_end = swift + lower[swift..].find('>')?;
    let b64: String = attribute(&body[swift..tag_end], "b64")?
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    serde_json::from_slice(&engine.decode(b64).ok()?).ok()
}

/// Some senders put the activity as escaped JSON text among the child tags.
fn from_json_text(body: &str) -> Option<Value> {
    body.split('<')
        .filter_map(|part| {
            part.split_once('>')
                .map_or(Some(part), |(_, text)| Some(text))
        })
        .map(html_escape::decode_html_entities)
        .find(|text| text.trim_start().starts_with('{'))
        .and_then(|text| serde_json::from_str(text.trim()).ok())
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    for quote in ['"', '\''] {
        for space in [' ', '\t', '\n'] {
            let needle = format!("{space}{name}={quote}");
            if let Some(at) = lower.find(&needle) {
                let start = at + needle.len();
                let end = tag[start..].find(quote)?;
                return Some(&tag[start..start + end]);
            }
        }
    }
    None
}

fn adaptive(card: &Value, out: &mut Lines, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Some(items) = card.get("body").and_then(Value::as_array) {
        for item in items {
            element(item, out, depth);
        }
    }
    actions(card.get("actions"), out, depth);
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
        "ActionSet" => actions(item.get("actions"), out, depth),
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

fn actions(actions: Option<&Value>, out: &mut Lines, depth: usize) {
    for action in actions.and_then(Value::as_array).into_iter().flatten() {
        match action.get("type").and_then(Value::as_str) {
            Some("Action.OpenUrl") => out.link(
                action.get("title").and_then(Value::as_str).unwrap_or(""),
                action.get("url").and_then(Value::as_str).unwrap_or(""),
            ),
            Some("Action.ShowCard") => {
                if let Some(card) = action.get("card") {
                    adaptive(card, out, depth + 1);
                }
            }
            _ => {}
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
            .or_else(|| {
                action
                    .get("target")
                    .and_then(Value::as_array)
                    .and_then(|t| t.first())
            })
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

    fn is_empty(&self) -> bool {
        self.html.is_empty()
    }

    fn push(&mut self, line: String) {
        if !self.full() {
            self.html.push(line);
        }
    }

    fn text(&mut self, text: &str, heading: bool) {
        let (text, links) = markdown_links(&clean(text));
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let line = html_escape::encode_text(line.trim());
            self.push(if heading {
                format!("<p><b>{line}</b></p>")
            } else {
                format!("<p>{line}</p>")
            });
        }
        for (title, url) in links {
            self.link(&title, &url);
        }
    }

    fn fact(&mut self, name: &str, value: &str) {
        let (name, value) = (clean(name), clean(value));
        if name.trim().is_empty() && value.trim().is_empty() {
            return;
        }
        let value = value
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(MAX_FACT_LINES)
            .map(|l| html_escape::encode_text(l).into_owned())
            .collect::<Vec<_>>()
            .join("<br>");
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
        if !web || url.len() > MAX_URL_LEN {
            return;
        }
        let title = clean(title);
        let title = if title.trim().is_empty() {
            url.chars().take(MAX_LINK_TEXT).collect()
        } else {
            title.trim().to_owned()
        };
        self.push(format!(
            "<p><a href=\"{}\">{}</a></p>",
            html_escape::encode_double_quoted_attribute(url),
            html_escape::encode_text(&title)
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
        html_escape::decode_html_entities(&text).into_owned()
    };
    text.replace("**", "")
}

/// `[title](url)` links pulled out of Markdown text: the text keeps the
/// title, and the links go through [`Lines::link`] like card buttons.
fn markdown_links(text: &str) -> (String, Vec<(String, String)>) {
    let mut out = String::with_capacity(text.len());
    let mut links = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let parsed = after.split_once("](").and_then(|(title, tail)| {
            let (url, tail) = tail.split_once(')')?;
            (!title.contains('[') && !url.contains(char::is_whitespace))
                .then_some((title, url, tail))
        });
        match parsed {
            Some((title, url, tail)) => {
                out.push_str(&rest[..open]);
                out.push_str(title);
                links.push((title.to_owned(), url.to_owned()));
                rest = tail;
            }
            None => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    (out, links)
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

    #[test]
    fn a_picture_that_mentions_swift_is_not_a_card() {
        let content =
            "<URIObject type=\"Picture.1\" uri=\"x\">swift.1</URIObject><p>see swift.1</p>";
        assert!(!is_card(content));
    }

    #[test]
    fn fact_values_keep_a_few_lines() {
        let value = "a\n".repeat(500);
        let content = wrap(&adaptive_card(json!([
            {"type": "FactSet", "facts": [{"title": "Log", "value": value}]}
        ])));
        let html = to_html(&content).unwrap_or_default();
        assert_eq!(html.matches("<br>").count(), MAX_FACT_LINES - 1);
    }

    #[test]
    fn overlong_links_are_dropped_and_bare_links_shortened() {
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_LEN));
        let bare = format!("https://example.com/{}", "b".repeat(200));
        let card = json!({"attachments": [{"contentType": ADAPTIVE, "content": {"actions": [
            {"type": "Action.OpenUrl", "title": "Long", "url": long},
            {"type": "Action.OpenUrl", "title": "", "url": bare}
        ]}}]});
        let html = to_html(&wrap(&card)).unwrap_or_default();
        assert!(!html.contains("Long"), "{html}");
        let shown = html.rsplit_once("\">").map(|(_, t)| t).unwrap_or_default();
        assert_eq!(
            shown.trim_end_matches("</a></p>").chars().count(),
            MAX_LINK_TEXT
        );
    }

    #[test]
    fn markdown_links_become_web_links_only() {
        let content = wrap(&adaptive_card(json!([
            {"type": "TextBlock", "text": "See [the run](https://example.com/r) or [this](javascript:x)"}
        ])));
        assert_eq!(
            to_html(&content).as_deref(),
            Some("<p>See the run or this</p><p><a href=\"https://example.com/r\">the run</a></p>")
        );
    }

    #[test]
    fn shown_cards_and_fallback_text_are_read() {
        let card = json!({"attachments": [{"contentType": ADAPTIVE, "content": {
            "body": [],
            "actions": [{"type": "Action.ShowCard", "card": {"body": [
                {"type": "TextBlock", "text": "Details"}
            ]}}]
        }}]});
        assert_eq!(to_html(&wrap(&card)).as_deref(), Some("<p>Details</p>"));
        let empty = json!({"attachments": [{"contentType": ADAPTIVE, "content": {
            "body": [{"type": "Image", "url": "https://example.com/x.png"}],
            "fallbackText": "Approval needed"
        }}]});
        assert_eq!(
            to_html(&wrap(&empty)).as_deref(),
            Some("<p>Approval needed</p>")
        );
    }

    #[test]
    fn wrapped_unpadded_base64_after_non_ascii_text_is_read() {
        let activity = adaptive_card(json!([{"type": "TextBlock", "text": "Hej"}]));
        let b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(activity.to_string());
        let (head, tail) = b64.split_at(b64.len() / 2);
        let content = format!(
            "<URIObject type=\"SWIFT.1\"><Title>Kort æøå</Title><Swift b64=\"{head}\n{tail}\"/></URIObject>"
        );
        assert_eq!(to_html(&content).as_deref(), Some("<p>Hej</p>"));
    }

    #[test]
    fn escaped_json_after_other_children_is_read() {
        let activity = adaptive_card(json!([{"type": "TextBlock", "text": "Hi"}]));
        let content = format!(
            "<URIObject type=\"SWIFT.1\"><Title>Card</Title>{}</URIObject>",
            html_escape::encode_text(&activity.to_string())
        );
        assert_eq!(to_html(&content).as_deref(), Some("<p>Hi</p>"));
    }

    #[test]
    fn entities_in_card_text_are_decoded_once() {
        let content = wrap(&adaptive_card(json!([
            {"type": "TextBlock", "text": "R&amp;D &lt;b&gt;"}
        ])));
        assert_eq!(
            to_html(&content).as_deref(),
            Some("<p>R&amp;D &lt;b&gt;</p>")
        );
    }
}
