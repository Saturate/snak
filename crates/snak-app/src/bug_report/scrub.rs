//! Takes out of log text what a bug report must not carry: the home folder,
//! tokens, ids, emails, query strings and the names Snak knows about.

use std::collections::HashMap;
use std::path::Path;

const REDACTED: &str = "<redacted>";
const NAME: &str = "<name>";
const EMAIL: &str = "<email>";
const QUERY: &str = "?<query>";
const USER: &str = "<user>";
/// Runs this long with digits in them are ids or secrets, not words.
const LONG_RUN: usize = 24;
const LONG_RUN_DIGITS: usize = 4;
const JWT_PREFIX: &str = "eyJ";
const MIN_JWT_LEN: usize = 16;
const MIN_PHONE_DIGITS: usize = 7;
/// Name parts shorter than this match too many ordinary words.
const MIN_NAME_PART: usize = 3;
/// Words never treated as names: the backend's fallback author, words in
/// log targets that a bot's name ("Microsoft Teams") could share, and the
/// scrubber's own placeholders.
const NOT_NAMES: &[&str] = &[
    "snak",
    "teams",
    "user",
    "name",
    "unknown",
    "microsoft",
    "redacted",
    "email",
    "query",
];
/// Placeholders the earlier passes put in; the name pass copies them as they are.
const PLACEHOLDERS: &[&str] = &[REDACTED, NAME, EMAIL, "<query>", USER];
/// Keys whose value is a secret wherever they appear, even after `key: `.
const STRONG_SECRET_KEYS: &[&str] = &["token", "secret", "password", "passwd", "cookie"];
const EXACT_STRONG_SECRET_KEYS: &[&str] = &["pass", "pwd"];
/// Keys whose value stays secret even when it is only digits, like a PIN.
/// Other keys with a number for a value (`code=4097`, `tokens=5`) are
/// diagnostics.
const PASSWORD_KEYS: &[&str] = &["password", "passwd", "secret"];
const EXACT_PASSWORD_KEYS: &[&str] = &["pass", "pwd", "pin"];
/// Between a key and its value, with whitespace taken out, for keys that
/// are secret wherever they appear (`token: abc`, Rust's `token: "abc"`).
const STRONG_SEPARATORS: &[&str] = &[":", ":\"", ":'", "="];
/// Auth schemes whose next word is the credential.
const AUTH_SCHEMES: &[&str] = &["bearer", "basic"];
/// A value this long after a bare `token ` is the token itself.
const MIN_BARE_TOKEN_LEN: usize = 16;
/// Teams user ids: `8:live:<handle>`, `8:orgid:<guid>`.
const USER_ID_KINDS: &[&str] = &["live", "orgid"];
/// Between a JSON key and its value, with whitespace taken out, plain and
/// escaped inside a JSON string.
const JSON_SEPARATORS: &[&str] = &["\":\"", "\":", "\\\":\\\"", "\\\":", ":\"", ":'", "="];
/// Keys whose value is a secret after `=` or as a JSON field.
const SECRET_KEYS: &[&str] = &["session", "signature", "apikey", "api_key"];
const EXACT_SECRET_KEYS: &[&str] = &["auth", "authorization", "key", "code", "sig", "pin"];
const USER_DIRS: &[&str] = &["/Users/", "/home/", "\\Users\\", "/personal/"];
const ID_DOMAINS: &[&str] = &["thread.", "unq."];

/// What to take out of log lines, built once per report.
pub struct Scrubber {
    home: Option<String>,
    names: NameTrie,
}

/// Lowercased names as a trie, so finding the longest name at a position
/// costs the length of that name, however many names share its start.
#[derive(Default)]
struct NameTrie {
    nodes: Vec<TrieNode>,
}

#[derive(Default)]
struct TrieNode {
    children: HashMap<char, usize>,
    ends_name: bool,
}

impl NameTrie {
    fn insert(&mut self, name: &[char]) {
        if self.nodes.is_empty() {
            self.nodes.push(TrieNode::default());
        }
        let mut node = 0;
        for &c in name {
            node = match self.nodes[node].children.get(&c) {
                Some(&next) => next,
                None => {
                    self.nodes.push(TrieNode::default());
                    let next = self.nodes.len() - 1;
                    self.nodes[node].children.insert(c, next);
                    next
                }
            };
        }
        self.nodes[node].ends_name = true;
    }

    fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// How many chars of `text` from `start` make up the longest name,
    /// ignoring case and ending at a word boundary.
    fn longest_at(&self, text: &[char], start: usize) -> Option<usize> {
        let mut node = 0;
        let mut longest = None;
        'walk: for (offset, c) in text[start..].iter().enumerate() {
            for lowered in c.to_lowercase() {
                match self.nodes[node].children.get(&lowered) {
                    Some(&next) => node = next,
                    None => break 'walk,
                }
            }
            let end = start + offset + 1;
            if self.nodes[node].ends_name && text.get(end).is_none_or(|c| !c.is_alphanumeric()) {
                longest = Some(offset + 1);
            }
        }
        longest
    }
}

impl Scrubber {
    /// `people` are display names, matched whole and by each part of three
    /// letters or more.
    pub fn new(home: Option<&Path>, people: impl IntoIterator<Item = String>) -> Self {
        let mut names: Vec<String> = Vec::new();
        for person in people {
            let person = person.trim();
            names.extend(
                person
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|part| part.matches(char::is_alphanumeric).count() >= MIN_NAME_PART)
                    .map(str::to_string),
            );
            names.push(person.to_string());
        }
        let mut trie = NameTrie::default();
        for name in names {
            let lowered: String = name.chars().flat_map(char::to_lowercase).collect();
            let long_enough = lowered.matches(char::is_alphanumeric).count() >= MIN_NAME_PART;
            if long_enough && !NOT_NAMES.contains(&lowered.as_str()) {
                trie.insert(&lowered.chars().collect::<Vec<_>>());
            }
        }
        Self {
            home: home
                .map(|h| {
                    h.to_string_lossy()
                        .trim_end_matches(['/', '\\'])
                        .to_string()
                })
                .filter(|h| !h.is_empty()),
            names: trie,
        }
    }

    pub fn scrub(&self, text: &str) -> String {
        let text = match &self.home {
            Some(home) => replace_home(text, home),
            None => text.to_string(),
        };
        let text = other_user_dirs(&text);
        let text = strip_queries(&text);
        let text = secret_runs(&text);
        self.names_out(&text)
    }

    fn names_out(&self, text: &str) -> String {
        if self.names.is_empty() {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < chars.len() {
            if let Some(placeholder) = placeholder_at(&chars, i) {
                out.push_str(placeholder);
                i += placeholder.chars().count();
                continue;
            }
            let at_word_start = i == 0 || !chars[i - 1].is_alphanumeric();
            match at_word_start
                .then(|| self.names.longest_at(&chars, i))
                .flatten()
            {
                Some(len) => {
                    out.push_str(NAME);
                    i += len;
                }
                None => {
                    out.push(chars[i]);
                    i += 1;
                }
            }
        }
        out
    }
}

fn placeholder_at(text: &[char], start: usize) -> Option<&'static str> {
    if text[start] != '<' {
        return None;
    }
    PLACEHOLDERS.iter().copied().find(|p| {
        let len = p.chars().count();
        text.get(start..start + len)
            .is_some_and(|slice| slice.iter().copied().eq(p.chars()))
    })
}

/// The home folder becomes `~`, where it ends at a path boundary, so
/// `/Users/alice2` is not taken for `/Users/alice`.
fn replace_home(text: &str, home: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(home) {
        let after = &rest[at + home.len()..];
        let boundary = after
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.')));
        out.push_str(&rest[..at]);
        out.push_str(if boundary { "~" } else { home });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `/Users/someone/...` becomes `/Users/<user>/...`, for paths under a home
/// folder other than this user's.
fn other_user_dirs(text: &str) -> String {
    let mut out = text.to_string();
    for dir in USER_DIRS {
        let mut result = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(at) = rest.find(dir) {
            let (before, after) = rest.split_at(at + dir.len());
            result.push_str(before);
            let end = after
                .find(|c: char| c == '/' || c == '\\' || c.is_whitespace() || c == '"' || c == '\'')
                .unwrap_or(after.len());
            if end > 0 {
                result.push_str(USER);
            }
            rest = &after[end..];
        }
        result.push_str(rest);
        out = result;
    }
    out
}

/// Cuts the query and fragment off every URL; they can carry signatures.
fn strip_queries(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        let (before, after) = rest.split_at(scheme);
        out.push_str(before);
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '>')
            .unwrap_or(after.len());
        let url = &after[..end];
        match url.find(['?', '#']) {
            Some(q) => {
                out.push_str(&url[..q]);
                out.push_str(QUERY);
            }
            None => out.push_str(url),
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn is_run_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '=' | '%' | '@')
}

/// Replaces tokens, ids, emails and phone numbers, and the value after a
/// secret-sounding key or an auth scheme. `%3D` and `%3A` are decoded first,
/// so URL-encoded `key=value` pairs are seen.
fn secret_runs(text: &str) -> String {
    let text = text
        .replace("%3D", "=")
        .replace("%3d", "=")
        .replace("%3A", ":")
        .replace("%3a", ":")
        .replace("%40", "@");
    let mut out = String::with_capacity(text.len());
    let mut previous: Option<String> = None;
    let mut separator = String::new();
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        if !is_run_char(c) {
            separator.push(c);
            out.push(c);
            chars.next();
            continue;
        }
        let mut run = String::new();
        while let Some(&c) = chars.peek() {
            if !is_run_char(c) {
                break;
            }
            run.push(c);
            chars.next();
        }
        if run == "=" && previous.is_some() {
            separator.push('=');
            out.push('=');
            continue;
        }
        let follows_secret = previous.as_deref().is_some_and(|p| {
            let p = p.to_ascii_lowercase();
            let spaced = !separator.is_empty() && separator.chars().all(char::is_whitespace);
            let compact = separator.replace(char::is_whitespace, "");
            (AUTH_SCHEMES.contains(&p.as_str()) && spaced)
                || (USER_ID_KINDS.contains(&p.as_str()) && separator == ":")
                || (is_secret_value(&p, &run)
                    && ((is_strong_secret_key(&p)
                        && STRONG_SEPARATORS.contains(&compact.as_str()))
                        || (is_strong_secret_key(&p) && spaced && run.len() >= MIN_BARE_TOKEN_LEN)
                        || (is_secret_key(&p) && JSON_SEPARATORS.contains(&compact.as_str()))))
        });
        let secret_pair = has_secret_pair(&run);
        if follows_secret {
            out.push_str(REDACTED);
        } else {
            out.push_str(&classify(&run));
        }
        if follows_secret || secret_pair {
            while chars.peek().is_some_and(|&c| !ends_secret(c)) {
                chars.next();
            }
        }
        previous = Some(run);
        separator.clear();
    }
    out
}

/// Where a secret value stops once one has started: base64 and URL-safe
/// tokens hold `/`, `+` and `=`, so only these end it.
fn ends_secret(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '\\' | '&' | ',' | ';' | ')' | ']' | '}' | '>'
        )
}

fn is_strong_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    STRONG_SECRET_KEYS.iter().any(|secret| key.contains(secret))
        || EXACT_STRONG_SECRET_KEYS.contains(&key.as_str())
}

/// Whether `value` after the secret key `key` is a secret, not a count or
/// a status code.
fn is_secret_value(key: &str, value: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let password = PASSWORD_KEYS.iter().any(|p| key.contains(p))
        || EXACT_PASSWORD_KEYS.contains(&key.as_str());
    !value.is_empty() && (password || !value.chars().all(|c| c.is_ascii_digit()))
}

fn is_secret_key(key: &str) -> bool {
    let lowered = key.to_ascii_lowercase();
    is_strong_secret_key(key)
        || SECRET_KEYS.iter().any(|secret| lowered.contains(secret))
        || EXACT_SECRET_KEYS.contains(&lowered.as_str())
}

/// One run, in a single pass: each piece after an `=` is redacted when the
/// piece before it is a secret key, and judged as a word otherwise.
fn classify(run: &str) -> String {
    let mut out = String::with_capacity(run.len());
    let mut secret_key: Option<&str> = None;
    for (i, piece) in run.split('=').enumerate() {
        if i > 0 {
            out.push('=');
        }
        if secret_key.is_some_and(|key| is_secret_value(key, piece)) {
            out.push_str(REDACTED);
        } else if !piece.is_empty() {
            out.push_str(&classify_word(piece));
        }
        secret_key = is_secret_key(piece).then_some(piece);
    }
    out
}

/// Whether some `key=value` in the run has a secret key and a value.
fn has_secret_pair(run: &str) -> bool {
    let mut pieces = run.split('=').peekable();
    while let Some(piece) = pieces.next() {
        if is_secret_key(piece)
            && pieces
                .peek()
                .is_some_and(|next| is_secret_value(piece, next))
        {
            return true;
        }
    }
    false
}

fn classify_word(run: &str) -> String {
    if let Some((local, domain)) = run.rsplit_once('@')
        && !local.is_empty()
        && domain.contains('.')
    {
        if ID_DOMAINS.iter().any(|d| domain.starts_with(d)) {
            return format!("{}@{domain}", classify_token(local));
        }
        return EMAIL.to_string();
    }
    classify_token(run)
}

fn classify_token(run: &str) -> String {
    if run.starts_with(JWT_PREFIX) && run.len() >= MIN_JWT_LEN {
        return REDACTED.to_string();
    }
    let digits = run.matches(|c: char| c.is_ascii_digit()).count();
    if run.chars().count() >= LONG_RUN && digits >= LONG_RUN_DIGITS {
        return REDACTED.to_string();
    }
    if run.starts_with('+') && digits >= MIN_PHONE_DIGITS {
        return REDACTED.to_string();
    }
    run.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrubber() -> Scrubber {
        Scrubber::new(
            Some(Path::new("/Users/alice")),
            ["Maja Holm".to_string(), "Jonas Berg".to_string()],
        )
    }

    #[test]
    fn ordinary_log_lines_pass_through_unchanged() {
        let line =
            "2026-12-28T10:15:02.481Z  INFO snak::teams::trouter: connected attempt=2 after=1.5s";
        assert_eq!(scrubber().scrub(line), line);
    }

    #[test]
    fn the_home_folder_becomes_a_tilde() {
        assert_eq!(
            scrubber().scrub("cannot read /Users/alice/Library/Logs/Snak/snak.log"),
            "cannot read ~/Library/Logs/Snak/snak.log"
        );
    }

    #[test]
    fn other_home_folders_lose_their_user_name() {
        assert_eq!(
            scrubber().scrub("panicked at /Users/bob/src/snak/app.rs:12 and /home/carol/x"),
            "panicked at /Users/<user>/src/snak/app.rs:12 and /home/<user>/x"
        );
    }

    #[test]
    fn bearer_tokens_and_jwts_are_redacted() {
        let line = "header Authorization: Bearer abc.def and eyJhbGciOiJIUzI1NiJ9.e30.sig";
        assert_eq!(
            scrubber().scrub(line),
            "header Authorization: Bearer <redacted> and <redacted>"
        );
    }

    #[test]
    fn auth_module_messages_keep_their_text() {
        let line = "WARN snak::teams::auth: refresh failed status=401";
        assert_eq!(scrubber().scrub(line), line);
    }

    #[test]
    fn values_of_secret_keys_are_redacted() {
        assert_eq!(
            scrubber().scrub(
                r#"skypetoken=short refresh_token: x {"accessToken":"abc"} code=q status_code=401"#
            ),
            r#"skypetoken=<redacted> refresh_token: <redacted> {"accessToken":"<redacted>"} code=<redacted> status_code=401"#
        );
    }

    #[test]
    fn guids_and_teams_ids_are_redacted() {
        let line = "chat 19:3f2a9c1e-7b44-4d2a-9a10-0c5e7d8b9f01@thread.v2 user 8:orgid:3f2a9c1e-7b44-4d2a-9a10-0c5e7d8b9f01";
        assert_eq!(
            scrubber().scrub(line),
            "chat 19:<redacted>@thread.v2 user 8:orgid:<redacted>"
        );
    }

    #[test]
    fn emails_and_phone_numbers_are_redacted() {
        assert_eq!(
            scrubber().scrub("from maja.holm@example.com call +4512345678"),
            "from <email> call <redacted>"
        );
    }

    #[test]
    fn urls_lose_their_query_and_fragment() {
        assert_eq!(
            scrubber().scrub("GET https://api.example.com/v1/img?sig=abc&exp=1#frag done"),
            "GET https://api.example.com/v1/img?<query> done"
        );
    }

    #[test]
    fn known_names_are_replaced_whole_and_by_part_ignoring_case() {
        assert_eq!(
            scrubber().scrub("typing: Maja Holm, then JONAS in Platform squad"),
            "typing: <name>, then <name> in Platform squad"
        );
    }

    #[test]
    fn names_only_match_whole_words() {
        assert_eq!(scrubber().scrub("Majakowski holmium"), "Majakowski holmium");
    }

    #[test]
    fn short_name_parts_are_not_matched_alone() {
        let scrubber = Scrubber::new(None, ["Al Bo".to_string()]);
        assert_eq!(
            scrubber.scrub("Al went to Bo, al bo"),
            "Al went to Bo, <name>"
        );
    }

    #[test]
    fn a_longer_home_folder_with_the_same_start_is_not_taken_for_home() {
        assert_eq!(
            scrubber().scrub("/Users/alice2/x and /Users/alice"),
            "/Users/<user>/x and ~"
        );
    }

    #[test]
    fn escaped_json_secrets_are_redacted() {
        assert_eq!(
            scrubber().scrub(r#"body {\"skypeToken\":\"abc\",\"refresh_token\": \"def\"}"#),
            r#"body {\"skypeToken\":\"<redacted>\",\"refresh_token\": \"<redacted>\"}"#
        );
    }

    #[test]
    fn basic_auth_and_bearer_after_any_whitespace_are_redacted() {
        assert_eq!(
            scrubber().scrub("Authorization: Basic dXNlcjpwYXNz and Bearer\tabc"),
            "Authorization: Basic <redacted> and Bearer\t<redacted>"
        );
    }

    #[test]
    fn passwords_after_a_colon_and_space_are_redacted() {
        assert_eq!(
            scrubber().scrub("pass: hunter2 password: hunter3 passed: yes"),
            "pass: <redacted> password: <redacted> passed: yes"
        );
    }

    #[test]
    fn a_long_value_after_a_bare_token_word_is_redacted() {
        assert_eq!(
            scrubber().scrub("token AbCdEfGhIjKlMnOpQr token refresh failed"),
            "token <redacted> token refresh failed"
        );
    }

    #[test]
    fn url_encoded_secret_pairs_are_redacted() {
        assert_eq!(
            scrubber().scrub("state=access_token%3Dabc"),
            "state=access_token=<redacted>"
        );
    }

    #[test]
    fn live_and_orgid_user_ids_are_redacted() {
        assert_eq!(
            scrubber().scrub("from 8:live:maja.holm_1 and 8:orgid:abc"),
            "from 8:live:<redacted> and 8:orgid:<redacted>"
        );
    }

    #[test]
    fn sharepoint_personal_folders_lose_their_user() {
        assert_eq!(
            scrubber()
                .scrub("GET https://x.sharepoint.com/personal/maja_contoso_com/Documents/a.png"),
            "GET https://x.sharepoint.com/personal/<user>/Documents/a.png"
        );
    }

    #[test]
    fn scrubbing_thousands_of_names_over_a_full_log_is_fast() {
        let people = (0..6000).map(|i| format!("Person{i} Surname{i}"));
        let scrubber = Scrubber::new(None, people);
        let log = "2026-12-28T10:15:02.481Z INFO snak::app: something happened here\n".repeat(2000);
        let start = std::time::Instant::now();
        let out = scrubber.scrub(&log);
        assert!(out.len() >= log.len() / 2);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
    }

    fn on_a_small_stack(text: String) -> std::time::Duration {
        const SMALL_STACK: usize = 256 * 1024;
        let scrubber = scrubber();
        std::thread::Builder::new()
            .stack_size(SMALL_STACK)
            .spawn(move || {
                let start = std::time::Instant::now();
                scrubber.scrub(&text);
                start.elapsed()
            })
            .ok()
            .and_then(|handle| handle.join().ok())
            .unwrap_or(std::time::Duration::MAX)
    }

    #[test]
    fn a_line_of_equals_signs_does_not_overflow_the_stack() {
        let took = on_a_small_stack("=".repeat(100_000));
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn a_chain_of_thread_ids_does_not_overflow_the_stack() {
        let took = on_a_small_stack("a@thread.".repeat(20_000));
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn secret_values_are_redacted_past_slashes_and_pluses() {
        assert_eq!(
            scrubber()
                .scrub("Authorization: Basic dXNl/cjpw+YXNz next client_secret=abc/defGHI+jk&x=1"),
            "Authorization: Basic <redacted> next client_secret=<redacted>&x=1"
        );
    }

    #[test]
    fn name_parts_split_on_punctuation_too() {
        let scrubber = Scrubber::new(
            None,
            ["Jensen, Allan".to_string(), "Ole Hansen-Berg".to_string()],
        );
        assert_eq!(
            scrubber.scrub("Jensen and Allan met Hansen and Berg"),
            "<name> and <name> met <name> and <name>"
        );
    }

    #[test]
    fn json_keys_with_space_around_the_colon_are_redacted() {
        assert_eq!(
            scrubber().scrub(r#"{"accessToken" : "abc", \"skypeToken\" :\"def\"}"#),
            r#"{"accessToken" : "<redacted>", \"skypeToken\" :\"<redacted>\"}"#
        );
    }

    #[test]
    fn numeric_values_of_weak_keys_stay_as_diagnostics() {
        let line = "call ended code=4097 session_count=2 tokens=5 max_tokens=10 pin=1234 token: 77";
        assert_eq!(
            scrubber().scrub(line),
            "call ended code=4097 session_count=2 tokens=5 max_tokens=10 pin=<redacted> token: 77"
        );
    }

    #[test]
    fn placeholders_and_log_targets_are_not_taken_for_names() {
        let scrubber = Scrubber::new(
            Some(Path::new("/Users/alice")),
            [
                "Unknown".to_string(),
                "Microsoft Teams".to_string(),
                "User Name".to_string(),
            ],
        );
        let line = "snak::teams::auth: /Users/bob/x by Unknown, Microsoft Teams";
        assert_eq!(
            scrubber.scrub(line),
            "snak::teams::auth: /Users/<user>/x by Unknown, <name>"
        );
    }

    #[test]
    fn many_names_with_the_same_first_word_match_fast() {
        let people = (0..3000).map(|i| format!("Anna Person{i}"));
        let scrubber = Scrubber::new(None, people);
        let text = "anna ".repeat(20_000) + "Anna Person2999";
        let start = std::time::Instant::now();
        let out = scrubber.scrub(&text);
        assert!(out.ends_with("<name> <name>"), "{}", &out[out.len() - 40..]);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn rust_debug_and_spaced_equals_separators_are_seen() {
        assert_eq!(
            scrubber().scrub(
                r#"Auth { token: "abc", secret: 'def' } api_key = ghi from maja%40example.com"#
            ),
            r#"Auth { token: "<redacted>", secret: '<redacted>' } api_key = <redacted> from <email>"#
        );
    }
}
