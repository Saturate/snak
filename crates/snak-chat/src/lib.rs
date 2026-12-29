//! The chat model the UI is written against. Nothing here knows about Teams:
//! a backend translates its service into these types.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Local, Utc};
use tokio::sync::mpsc;

pub type Result<T> = std::result::Result<T, ChatError>;
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// The most unread messages [`ChatBackend::unread_count`] tells apart; at
/// this many the UI shows "20+".
pub const UNREAD_COUNT_LIMIT: u32 = 20;

#[derive(Debug, Clone, thiserror::Error)]
pub enum ChatError {
    /// Credentials are gone or rejected; the user has to sign in again.
    #[error("session expired: {0}")]
    SessionExpired(String),
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConversationId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MessageId(pub String);

/// One call, as the backend names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallId(pub String);

/// What channels belong to: a Teams team, a Slack workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Group {
    /// Stable across renames, so saved layouts keep working.
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationKind {
    /// A channel inside a group (a Teams team, a Slack workspace section).
    /// Channel posts carry threads.
    Channel {
        group: Group,
    },
    Direct,
    Group,
}

#[derive(Debug, Clone)]
pub struct Conversation {
    pub id: ConversationId,
    pub kind: ConversationKind,
    pub title: String,
    pub unread: bool,
    /// Muted in the service itself (e.g. in Teams).
    pub muted: bool,
    pub last_activity: Option<DateTime<Utc>>,
    /// Latest message as "Author: text".
    pub preview: Option<String>,
    /// Hidden by the service (e.g. a chat closed in Teams), not by the user.
    pub service_hidden: bool,
}

impl Conversation {
    pub fn is_channel(&self) -> bool {
        matches!(self.kind, ConversationKind::Channel { .. })
    }

    pub fn group(&self) -> Option<&Group> {
        match &self.kind {
            ConversationKind::Channel { group } => Some(group),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// Sanitised HTML the UI can render as-is.
    Html(String),
    Text(String),
    Deleted,
    /// Calls, joins and other system events, shown as one muted line.
    Event(String),
    /// A meeting posted into the conversation, shown as a card.
    Meeting(Box<Meeting>),
}

/// A scheduled meeting, from the calendar or posted into a conversation.
#[derive(Clone, PartialEq, Eq)]
pub struct Meeting {
    /// Stable for the same meeting across fetches.
    pub id: String,
    /// The meeting's subject; empty when the service sent none.
    pub title: String,
    pub starts_at: DateTime<Utc>,
    /// `None` when the service gave no end, as for a meeting started ad hoc.
    pub ends_at: Option<DateTime<Utc>>,
    /// Opens the meeting in the service's own app. Always `https://`:
    /// backends drop any other link.
    pub join_url: Option<String>,
    /// The calendar's id for this occurrence, which a calendar entry and a
    /// card for the same meeting share. Compared, never shown.
    pub calendar_key: Option<String>,
    /// The times are a recurring series' first occurrence, not this one's,
    /// so they say neither when this one runs nor which calendar entry it is.
    pub series_times: bool,
}

impl Meeting {
    /// The title, or a stand-in when the service sent none.
    pub fn display_title(&self) -> &str {
        if self.title.trim().is_empty() {
            "Meeting"
        } else {
            &self.title
        }
    }

    /// Started and not yet over. A meeting with no known end, or with a
    /// series' times, is never live: nothing says when it runs.
    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        !self.series_times && self.starts_at <= now && self.ends_at.is_some_and(|end| now < end)
    }

    pub fn has_ended(&self, now: DateTime<Utc>) -> bool {
        !self.series_times && self.ends_at.is_some_and(|end| end <= now)
    }

    /// This meeting's entry in `calendar`. With a calendar key, only an
    /// entry with the same key, the one starting nearest this meeting if a
    /// key repeats. Without one, the only entry with the same
    /// title, the same start and a known, equal end; two such entries
    /// match neither, since the wrong one would join the wrong meeting. A
    /// meeting with a series' times or no title matches nothing on times.
    pub fn match_in<'a>(&self, calendar: &'a [Meeting]) -> Option<&'a Meeting> {
        if self.series_times {
            return None;
        }
        if let Some(key) = &self.calendar_key {
            return calendar
                .iter()
                .filter(|m| {
                    m.calendar_key
                        .as_ref()
                        .is_some_and(|k| k.eq_ignore_ascii_case(key))
                })
                .min_by_key(|m| (m.starts_at - self.starts_at).abs());
        }
        let title = self.title.trim();
        if title.is_empty() {
            return None;
        }
        let mut same_times = calendar.iter().filter(|m| {
            !m.series_times
                && m.title.trim().eq_ignore_ascii_case(title)
                && m.starts_at == self.starts_at
                && self.ends_at.is_some()
                && m.ends_at == self.ends_at
        });
        match (same_times.next(), same_times.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    }

    /// Where to join: this meeting's own link, or else the link of its
    /// entry in `calendar`. Only ever `https://`.
    pub fn join_url_from<'a>(&'a self, calendar: &'a [Meeting]) -> Option<&'a str> {
        self.safe_join_url()
            .or_else(|| self.match_in(calendar).and_then(Meeting::safe_join_url))
    }

    /// The next moment after `now` when one of `meetings` starts or ends,
    /// so a view can flip "Now" and "Ended" on time.
    pub fn next_change<'a>(
        meetings: impl IntoIterator<Item = &'a Meeting>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        meetings
            .into_iter()
            .filter(|m| !m.series_times)
            .flat_map(|m| [Some(m.starts_at), m.ends_at])
            .flatten()
            .filter(|t| *t > now)
            .min()
    }

    /// The join link, but only when it is plain `https://`, so a link from
    /// server data can never open a file or another app's scheme.
    pub fn safe_join_url(&self) -> Option<&str> {
        self.join_url.as_deref().filter(|url| is_https_url(url))
    }

    /// When it runs in local time: "14:00 to 14:30" today, with the day in
    /// front on any other day, and only the start when the end is unknown.
    /// A series' times keep only the time of day, which every occurrence
    /// shares.
    pub fn time_label(&self, now: DateTime<Utc>) -> String {
        let start = self.starts_at.with_timezone(&Local);
        let day =
            if self.series_times || start.date_naive() == now.with_timezone(&Local).date_naive() {
                String::new()
            } else {
                start.format("%a %-d %b ").to_string()
            };
        match self.ends_at {
            Some(end) => format!(
                "{day}{} to {}",
                start.format("%H:%M"),
                end.with_timezone(&Local).format("%H:%M")
            ),
            None => format!("{day}{}", start.format("%H:%M")),
        }
    }
}

/// Leaves out the title and link: subjects are private and debug output
/// ends up in logs.
impl std::fmt::Debug for Meeting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Meeting")
            .field("starts_at", &self.starts_at)
            .field("ends_at", &self.ends_at)
            .field("has_join_url", &self.join_url.is_some())
            .field("has_calendar_key", &self.calendar_key.is_some())
            .finish()
    }
}

/// An absolute `https://` URL with a host and no whitespace or control
/// characters.
pub fn is_https_url(url: &str) -> bool {
    let Some(rest) = url
        .get(..8)
        .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
        .map(|_| &url[8..])
    else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty()
        && !host.contains('@')
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImageRef {
    pub url: String,
    /// Size the sender's client reported, so space can be reserved before loading.
    pub width: Option<f32>,
    pub height: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct Reaction {
    /// The service's id for the reaction, passed back to [`ChatBackend::react`].
    pub key: String,
    pub emoji: String,
    pub count: usize,
    /// The signed-in user is one of the people who reacted.
    pub mine: bool,
}

/// A reaction offered on every message without opening a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickReaction {
    pub key: &'static str,
    pub emoji: &'static str,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: MessageId,
    pub author: String,
    pub author_id: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    pub body: Body,
    pub edited: bool,
    pub reactions: Vec<Reaction>,
    /// Images shown under the text; fetched through [`ChatBackend::image`].
    pub images: Vec<ImageRef>,
    /// Replies, oldest first. Only channel posts have them.
    pub replies: Vec<Message>,
    /// Sent from this client but not yet seen back from the service.
    pub pending: bool,
    /// The message @mentions the signed-in user.
    pub mentions_me: bool,
}

impl Message {
    /// Adds (`on`) or removes the user's reaction `key` in place, the way the
    /// service will once it has the change.
    pub fn set_my_reaction(&mut self, key: &str, emoji: &str, on: bool) {
        match self.reactions.iter_mut().find(|r| r.key == key) {
            Some(r) if r.mine != on => {
                r.mine = on;
                if on {
                    r.count += 1;
                } else {
                    r.count = r.count.saturating_sub(1);
                }
            }
            Some(_) => {}
            None if on => self.reactions.push(Reaction {
                key: key.to_string(),
                emoji: emoji.to_string(),
                count: 1,
                mine: true,
            }),
            None => {}
        }
        self.reactions.retain(|r| r.count > 0);
    }

    /// Slack groups a run of messages from one person; the header shows once.
    pub fn continues(&self, previous: &Message) -> bool {
        const GROUP_WINDOW_SECS: i64 = 5 * 60;
        let is_chat = |m: &Message| matches!(m.body, Body::Html(_) | Body::Text(_));
        is_chat(self)
            && is_chat(previous)
            && self.author_id.is_some()
            && self.author_id == previous.author_id
            && match (self.sent_at, previous.sent_at) {
                (Some(a), Some(b)) => (a - b).num_seconds().abs() < GROUP_WINDOW_SECS,
                _ => false,
            }
    }

    pub fn time_label(&self) -> String {
        let Some(sent) = self.sent_at else {
            return String::new();
        };
        let local = sent.with_timezone(&Local);
        if local.date_naive() == Local::now().date_naive() {
            local.format("%H:%M").to_string()
        } else {
            local.format("%a %e %b %H:%M").to_string()
        }
    }
}

#[derive(Debug, Clone)]
pub struct Me {
    pub id: String,
    pub display_name: String,
}

/// One page of a conversation's messages, and where the page before it
/// keeps going.
#[derive(Debug, Clone, Default)]
pub struct MessagesPage {
    /// Oldest first. Channel posts carry their replies.
    pub messages: Vec<Message>,
    /// Cursor for [`ChatBackend::older_messages`]; `None` once the service
    /// has run out of earlier messages.
    pub older: Option<String>,
}

/// One person's own details, for the profile panel.
#[derive(Debug, Clone)]
pub struct Profile {
    pub display_name: String,
    /// Profile photo bytes, when the backend can fetch one.
    pub photo: Option<Vec<u8>>,
    pub mail: Option<String>,
    pub job_title: Option<String>,
    pub phones: Vec<String>,
    /// Their 1:1 chat, when one exists.
    pub dm: Option<ConversationId>,
}

/// Someone in the service's directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonMatch {
    /// What [`ChatBackend::open_direct_chat`] takes.
    pub id: String,
    pub name: String,
    /// Mail or job title, to tell people with the same name apart.
    pub detail: Option<String>,
}

/// Someone named in a message being sent, so the service notifies them.
#[derive(Clone, PartialEq, Eq)]
pub struct Mention {
    /// A [`PersonMatch::id`].
    pub person: String,
    /// The name as it reads in the message.
    pub display: String,
}

impl std::fmt::Debug for Mention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mention").finish_non_exhaustive()
    }
}

/// A new message worth notifying about.
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    pub author: String,
    pub preview: String,
    pub mentions_me: bool,
}

#[derive(Debug, Clone)]
pub enum Event {
    /// Something changed in this conversation; refetch its messages.
    /// When the change is a new message from someone else, the hint
    /// carries enough to show a notification without fetching first.
    MessagesChanged(ConversationId, Option<IncomingMessage>),
    /// Unread state or the conversation list changed.
    ConversationsChanged,
    Connected,
    Reconnecting,
    /// Push stopped because credentials expired; the user has to sign in again.
    SessionExpired,
    /// Someone is typing in this conversation, or stopped. A stop doesn't
    /// always arrive (closed laptop, lost connection), so a started
    /// indicator also expires on its own after a few seconds.
    Typing {
        conversation: ConversationId,
        /// Display name, empty when unknown.
        user: String,
        stopped: bool,
    },
    /// Someone's presence changed; `presence` is the service's own word for
    /// it, e.g. Teams' `Available`, `Away` or `Offline`. `activity` is what
    /// they're doing, and `last_online` when they were last seen, if known.
    PresenceChanged {
        user: String,
        presence: String,
        activity: Option<String>,
        last_online: Option<String>,
    },
    /// Someone is calling. `caller` is a display name, empty when unknown;
    /// `group` when it's a group call rather than one person.
    IncomingCall {
        call: CallId,
        caller: String,
        group: bool,
    },
    /// The call stopped ringing: answered on another device, or ended.
    CallStopped(CallId),
    /// A call answered or placed in Snak has media flowing. `with` is a
    /// display name, empty when unknown.
    CallConnected {
        call: CallId,
        with: String,
    },
    /// A call in Snak is over, hung up by either side or dropped.
    CallEnded(CallId),
    /// A device of a call in Snak didn't open, such as the microphone on
    /// unmute. `message` is for the user and names the kind of device,
    /// never the device itself.
    CallDeviceFailed {
        call: CallId,
        message: String,
    },
    /// The service says it dropped pushes; refetch what is on screen.
    MissedUpdates,
}

/// One decoded picture from the other side of a call, BGRA, row by row
/// with no padding.
#[derive(Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<[u8]>,
    /// Grows with every new frame, so a viewer can tell a new one from the
    /// one it already shows.
    pub sequence: u64,
}

impl std::fmt::Debug for VideoFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("sequence", &self.sequence)
            .finish_non_exhaustive()
    }
}

/// A kind of device a call uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    Microphone,
    Speaker,
    Camera,
}

impl DeviceKind {
    pub const ALL: [DeviceKind; 3] = [
        DeviceKind::Microphone,
        DeviceKind::Speaker,
        DeviceKind::Camera,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DeviceKind::Microphone => "Microphone",
            DeviceKind::Speaker => "Speaker",
            DeviceKind::Camera => "Camera",
        }
    }
}

/// The devices calls can use, by the names the system gives them. A name
/// can say whose device it is (a headset named after its owner), so names
/// are for showing to the user and never for logs; `Debug` prints counts.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CallDevices {
    pub microphones: Vec<String>,
    pub speakers: Vec<String>,
    pub cameras: Vec<String>,
}

impl CallDevices {
    pub fn of(&self, kind: DeviceKind) -> &[String] {
        match kind {
            DeviceKind::Microphone => &self.microphones,
            DeviceKind::Speaker => &self.speakers,
            DeviceKind::Camera => &self.cameras,
        }
    }

    pub fn is_empty(&self) -> bool {
        DeviceKind::ALL.iter().all(|kind| self.of(*kind).is_empty())
    }
}

impl std::fmt::Debug for CallDevices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallDevices")
            .field("microphones", &self.microphones.len())
            .field("speakers", &self.speakers.len())
            .field("cameras", &self.cameras.len())
            .finish()
    }
}

/// A signed-in chat service.
pub trait ChatBackend: Send + Sync {
    fn me(&self) -> &Me;

    fn conversations(&self) -> BoxFuture<'_, Vec<Conversation>>;

    /// The newest page of messages, oldest first. Channel posts carry
    /// their replies.
    fn messages<'a>(&'a self, id: &'a ConversationId) -> BoxFuture<'a, MessagesPage>;

    /// The next page of messages older than `older`, a cursor from an
    /// earlier [`ChatBackend::messages`] or `older_messages` response for
    /// this conversation. Oldest first, replies folded under their posts.
    fn older_messages<'a>(
        &'a self,
        id: &'a ConversationId,
        older: &'a str,
    ) -> BoxFuture<'a, MessagesPage>;

    fn send<'a>(
        &'a self,
        id: &'a ConversationId,
        reply_to: Option<&'a MessageId>,
        text: &'a str,
    ) -> BoxFuture<'a, ()>;

    /// Sends a message formatted as `html`, which the caller has already
    /// escaped and whose links it has checked. `text` is the same message as
    /// typed; backends without rich text send that instead. `mentions` are
    /// the people `html` names, each written there by
    /// [`ChatBackend::mention_html`] with its position in this list.
    fn send_html<'a>(
        &'a self,
        id: &'a ConversationId,
        reply_to: Option<&'a MessageId>,
        html: &'a str,
        text: &'a str,
        mentions: &'a [Mention],
    ) -> BoxFuture<'a, ()> {
        let _ = (html, mentions);
        self.send(id, reply_to, text)
    }

    /// The HTML that names `mention` in a message for
    /// [`ChatBackend::send_html`], where `index` is its position in the
    /// `mentions` passed along. Backends without mentions write `@` and the
    /// name as text.
    fn mention_html(&self, index: usize, mention: &Mention) -> String {
        let _ = index;
        escape_html(&format!("@{}", mention.display))
    }

    /// The people in a conversation other than the user, to offer first when
    /// mentioning someone. Empty when the backend can't list them.
    fn members<'a>(&'a self, _id: &'a ConversationId) -> BoxFuture<'a, Vec<PersonMatch>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Tells the service the user has read everything up to now, so other
    /// clients stop showing it as unread.
    fn mark_read<'a>(&'a self, id: &'a ConversationId) -> BoxFuture<'a, ()>;

    /// How many messages from other people came in after the read marker,
    /// counted up to [`UNREAD_COUNT_LIMIT`]. `None` when the service can't
    /// tell, and the UI keeps a plain dot.
    fn unread_count<'a>(&'a self, _id: &'a ConversationId) -> BoxFuture<'a, Option<u32>> {
        Box::pin(async { Ok(None) })
    }

    /// Image bytes for an [`ImageRef`]; services keep these behind auth.
    fn image<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Vec<u8>>;

    /// Link that hands a call for this conversation to another app, if any.
    fn call_url(&self, id: &ConversationId) -> Option<String>;

    /// Calls can run inside Snak rather than being handed to another app
    /// through [`ChatBackend::call_url`] and [`ChatBackend::answer_url`].
    fn calls_in_app(&self) -> bool {
        false
    }

    /// Starts a call in this conversation. [`Event::CallConnected`] follows
    /// once the other side picks up.
    fn place_call<'a>(&'a self, _conversation: &'a ConversationId) -> BoxFuture<'a, CallId> {
        Box::pin(async { Err(ChatError::Other("calls not supported".into())) })
    }

    /// A ringing call can be answered in Snak. When calls run in Snak but
    /// this is false, answering still hands off through
    /// [`ChatBackend::answer_url`].
    fn answers_in_app(&self) -> bool {
        self.calls_in_app()
    }

    /// The service has a test line that plays back what it hears.
    fn offers_sound_test(&self) -> bool {
        false
    }

    /// Calls the sound test line. [`Event::CallConnected`] follows.
    fn place_sound_test_call(&self) -> BoxFuture<'_, CallId> {
        Box::pin(async { Err(ChatError::Other("no sound test line".into())) })
    }

    /// Answers a ringing call. [`Event::CallConnected`] follows.
    fn answer<'a>(&'a self, _call: &'a CallId) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("calls not supported".into())) })
    }

    /// Turns a ringing call down, so the caller stops waiting.
    fn decline<'a>(&'a self, _call: &'a CallId) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("calls not supported".into())) })
    }

    /// Leaves a call placed or answered in Snak.
    fn hang_up<'a>(&'a self, _call: &'a CallId) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("calls not supported".into())) })
    }

    /// Stops (`true`) or resumes sending the microphone.
    fn set_muted<'a>(&'a self, _call: &'a CallId, _muted: bool) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("calls not supported".into())) })
    }

    /// Calls in Snak carry video both ways.
    fn video_in_calls(&self) -> bool {
        false
    }

    /// Starts (`true`) or stops sending the camera.
    fn set_camera<'a>(&'a self, _call: &'a CallId, _on: bool) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("video not supported".into())) })
    }

    /// The newest picture from the other side, or `None` while their camera
    /// is off. Only the newest is kept, so a slow viewer skips frames.
    fn remote_video(&self, _call: &CallId) -> Option<VideoFrame> {
        None
    }

    /// The camera was turned on but stopped delivering (unplugged, or
    /// taken by another app), so the UI should show it off.
    fn camera_stopped(&self, _call: &CallId) -> bool {
        false
    }

    /// The newest picture the user's own camera sends, for a self-view, or
    /// `None` while the camera is off.
    fn local_video(&self, _call: &CallId) -> Option<VideoFrame> {
        None
    }

    /// The microphones, speakers and cameras calls can use right now.
    /// Empty when the backend can't choose devices.
    fn list_devices(&self) -> BoxFuture<'_, CallDevices> {
        Box::pin(async { Ok(CallDevices::default()) })
    }

    /// Uses the device called `name` for `kind` from now on, including in
    /// a running call, which reopens just that device. `None`, or a name no
    /// device has when it is opened, means the system default.
    fn set_device<'a>(&'a self, _kind: DeviceKind, _name: Option<&'a str>) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("choosing devices not supported".into())) })
    }

    /// A call that was already connected when the app subscribed, which
    /// the app should show as its own: the id and who it is with.
    fn connected_call(&self) -> Option<(CallId, String)> {
        None
    }

    /// People in the directory whose name or mail matches, never the user.
    fn search_people<'a>(&'a self, _query: &'a str) -> BoxFuture<'a, Vec<PersonMatch>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// The one-on-one chat with a [`PersonMatch::id`], created when there is
    /// none yet. Creating sends nothing.
    fn open_direct_chat<'a>(&'a self, _person: &'a str) -> BoxFuture<'a, ConversationId> {
        Box::pin(async { Err(ChatError::Other("This service can't start chats".into())) })
    }

    /// Link that opens the app where an incoming call can be answered,
    /// while Snak can't answer calls itself.
    fn answer_url(&self, _call: &CallId) -> Option<String> {
        None
    }

    /// A person's own details. The key is a conversation id, a member id or
    /// whatever the backend's mention links carry; backends that know no
    /// people of their own return `None`.
    fn person(&self, _key: &str) -> BoxFuture<'_, Option<Profile>> {
        Box::pin(async { Ok(None) })
    }

    /// Replaces a message's content. Only the author's own messages can be edited.
    fn edit<'a>(
        &'a self,
        _conversation: &'a ConversationId,
        _message: &'a MessageId,
        _text: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("editing not supported".into())) })
    }

    /// Soft-deletes a message. Only the author's own messages can be deleted.
    fn delete<'a>(
        &'a self,
        _conversation: &'a ConversationId,
        _message: &'a MessageId,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("deleting not supported".into())) })
    }

    /// Reactions to offer on every message, in order. Empty hides the row.
    fn quick_reactions(&self) -> &'static [QuickReaction] {
        &[]
    }

    /// The reaction key that sends `emoji` (whose Unicode name is `name`,
    /// e.g. "thumbs up"), or `None` when only the quick reactions can be sent.
    fn emoji_reaction_key(&self, _emoji: &str, _name: &str) -> Option<String> {
        None
    }

    /// Adds the user's reaction `key` (a [`Reaction::key`] or [`QuickReaction::key`]).
    fn react<'a>(
        &'a self,
        _conversation: &'a ConversationId,
        _message: &'a MessageId,
        _key: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("reactions not supported".into())) })
    }

    /// Removes the user's reaction `key`.
    fn unreact<'a>(
        &'a self,
        _conversation: &'a ConversationId,
        _message: &'a MessageId,
        _key: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async { Err(ChatError::Other("reactions not supported".into())) })
    }

    /// Meetings on the user's calendar that haven't ended, soonest first,
    /// for roughly the next day. Empty when the service has no calendar.
    fn upcoming_meetings(&self) -> BoxFuture<'_, Vec<Meeting>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Searches message history. Returns up to `limit` results matching `query`.
    fn search<'a>(&'a self, _query: &'a str, _limit: usize) -> BoxFuture<'a, Vec<SearchResult>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Push updates. Backends without push return a receiver that never fires.
    fn subscribe(self: Arc<Self>) -> mpsc::Receiver<Event>;
}

/// One hit from [`ChatBackend::search`].
#[derive(Debug, Clone)]
pub struct SearchResult {
    pub conversation: ConversationId,
    pub conversation_title: String,
    pub message_id: MessageId,
    pub author: String,
    pub sent_at: Option<DateTime<Utc>>,
    /// Plain-text snippet with the match highlighted.
    pub snippet: String,
}

/// What the user needs to sign in with a device code.
#[derive(Debug, Clone)]
pub struct LoginPrompt {
    pub code: String,
    pub url: String,
    /// Backend-private state for finishing the login.
    pub handle: String,
    pub expires_in_secs: u64,
    pub poll_interval_secs: u64,
}

/// Creates a backend: from saved credentials, or through a sign-in.
pub trait Connector: Send + Sync {
    /// Shown on the sign-in screen, e.g. "Microsoft Teams".
    fn service_name(&self) -> &str;

    /// Signs in with saved credentials; `Ok(None)` if there are none.
    fn restore(&self) -> BoxFuture<'_, Option<Arc<dyn ChatBackend>>>;

    fn start_login(&self) -> BoxFuture<'_, LoginPrompt>;

    /// Waits for the user to finish the browser step.
    fn finish_login<'a>(&'a self, prompt: &'a LoginPrompt) -> BoxFuture<'a, Arc<dyn ChatBackend>>;

    /// Forgets saved credentials. Must return quickly: it runs on the UI
    /// thread, so slow cleanup belongs in the background.
    fn sign_out(&self);

    /// Where saved credentials live; an existing login moves across. On an
    /// error the old place stays in use.
    fn set_credential_storage(&self, storage: CredentialStorage) -> BoxFuture<'_, ()>;
}

/// `text` with `&`, `<`, `>`, `"` and `'` written as entities.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum CredentialStorage {
    #[default]
    Keychain,
    /// A plain file only the user can open, but any of their processes can read.
    File,
    /// A 1Password item, through the `op` CLI, in this account (sign-in address).
    OnePassword { account: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(author: &str, minute: u32) -> Message {
        Message {
            id: MessageId(format!("{author}{minute}")),
            author: author.into(),
            author_id: Some(author.into()),
            sent_at: chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 10, 15, 10, minute, 0).single(),
            body: Body::Text("x".into()),
            edited: false,
            reactions: Vec::new(),
            images: Vec::new(),
            replies: Vec::new(),
            pending: false,
            mentions_me: false,
        }
    }

    fn like(count: usize, mine: bool) -> Reaction {
        Reaction {
            key: "like".into(),
            emoji: "👍".into(),
            count,
            mine,
        }
    }

    #[test]
    fn mentions_debug_print_no_names() {
        let mention = Mention {
            person: "maja".into(),
            display: "Maja Holm".into(),
        };
        assert!(!format!("{mention:?}").contains("Maja"));
    }

    #[test]
    fn plain_mentions_are_escaped_text() {
        struct Plain;
        impl ChatBackend for Plain {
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
            fn subscribe(self: Arc<Self>) -> mpsc::Receiver<Event> {
                unreachable!()
            }
        }
        let mention = Mention {
            person: "x".into(),
            display: "<b>Ann & Bo</b>".into(),
        };
        assert_eq!(
            Plain.mention_html(0, &mention),
            "@&lt;b&gt;Ann &amp; Bo&lt;/b&gt;"
        );
    }

    #[test]
    fn reacting_adds_a_new_reaction_as_mine() {
        let mut m = message("a", 0);
        m.set_my_reaction("like", "👍", true);
        assert_eq!(m.reactions.len(), 1);
        assert!(m.reactions[0].mine);
        assert_eq!(m.reactions[0].count, 1);
    }

    #[test]
    fn reacting_joins_someone_elses_reaction() {
        let mut m = message("a", 0);
        m.reactions = vec![like(2, false)];
        m.set_my_reaction("like", "👍", true);
        assert_eq!((m.reactions[0].count, m.reactions[0].mine), (3, true));
    }

    #[test]
    fn reacting_twice_counts_once() {
        let mut m = message("a", 0);
        m.reactions = vec![like(1, true)];
        m.set_my_reaction("like", "👍", true);
        assert_eq!(m.reactions[0].count, 1);
    }

    #[test]
    fn unreacting_the_last_one_removes_the_reaction() {
        let mut m = message("a", 0);
        m.reactions = vec![like(1, true)];
        m.set_my_reaction("like", "👍", false);
        assert!(m.reactions.is_empty());
    }

    #[test]
    fn unreacting_leaves_others_reactions() {
        let mut m = message("a", 0);
        m.reactions = vec![like(2, false)];
        m.set_my_reaction("like", "👍", false);
        assert_eq!((m.reactions[0].count, m.reactions[0].mine), (2, false));
    }

    #[test]
    fn same_author_within_five_minutes_continues() {
        assert!(message("a", 4).continues(&message("a", 0)));
        assert!(!message("a", 20).continues(&message("a", 4)));
        assert!(!message("b", 5).continues(&message("a", 4)));
    }

    #[test]
    fn events_break_a_run() {
        let mut call = message("a", 1);
        call.body = Body::Event("Call".into());
        assert!(!call.continues(&message("a", 0)));
    }

    fn meeting(join_url: Option<&str>) -> Meeting {
        let at = |h| chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 10, 15, h, 0, 0).unwrap();
        Meeting {
            id: "m".into(),
            title: "Quarterly planning".into(),
            starts_at: at(10),
            ends_at: Some(at(11)),
            join_url: join_url.map(str::to_string),
            calendar_key: None,
            series_times: false,
        }
    }

    #[test]
    fn a_keyless_card_matches_on_times_only_with_the_same_title() {
        let card = meeting(None);
        let mut renamed = meeting(Some(JOIN));
        renamed.title = "Something else".into();
        assert_eq!(card.join_url_from(std::slice::from_ref(&renamed)), None);
        renamed.title = "  quarterly PLANNING ".into();
        assert_eq!(
            card.join_url_from(std::slice::from_ref(&renamed)),
            Some(JOIN)
        );
        let mut untitled = card.clone();
        untitled.title = String::new();
        let mut untitled_entry = meeting(Some(JOIN));
        untitled_entry.title = String::new();
        assert_eq!(untitled.join_url_from(&[untitled_entry]), None);
    }

    #[test]
    fn a_repeated_key_picks_the_entry_starting_nearest_the_card() {
        let mut card = meeting(None);
        card.calendar_key = Some("uid".into());
        let near_link = "https://teams.microsoft.com/near";
        let entry = |hours: i64, link: &str| {
            let mut m = meeting(Some(link));
            m.calendar_key = Some("uid".into());
            m.starts_at += chrono::Duration::hours(hours);
            m
        };
        let calendar = [
            entry(-24, "https://teams.microsoft.com/yesterday"),
            entry(0, near_link),
            entry(24, "https://teams.microsoft.com/tomorrow"),
        ];
        assert_eq!(card.join_url_from(&calendar), Some(near_link));
    }

    #[test]
    fn a_card_with_a_key_never_falls_back_to_another_keys_times() {
        let mut card = meeting(None);
        card.calendar_key = Some("uid-1".into());
        let mut other = meeting(Some(JOIN));
        other.calendar_key = Some("uid-2".into());
        assert_eq!(card.join_url_from(std::slice::from_ref(&other)), None);
        other.calendar_key = None;
        assert_eq!(card.join_url_from(&[other]), None);
    }

    #[test]
    fn two_entries_at_the_same_times_lend_a_card_no_link() {
        let card = meeting(None);
        let first = meeting(Some(JOIN));
        let second = meeting(Some("https://teams.microsoft.com/other"));
        assert_eq!(card.join_url_from(&[first.clone(), second]), None);
        assert!(card.match_in(std::slice::from_ref(&first)).is_some());
        let mut keyed_card = card.clone();
        keyed_card.calendar_key = Some("uid".into());
        let mut keyed = first;
        keyed.calendar_key = Some("uid".into());
        let decoy = meeting(Some("https://teams.microsoft.com/other"));
        assert_eq!(keyed_card.join_url_from(&[decoy, keyed]), Some(JOIN));
    }

    #[test]
    fn a_card_with_a_series_times_matches_nothing_and_never_ends() {
        let mut card = meeting(None);
        card.series_times = true;
        card.calendar_key = Some("uid".into());
        let mut entry = meeting(Some(JOIN));
        entry.calendar_key = Some("uid".into());
        assert_eq!(card.join_url_from(&[entry]), None);
        let much_later = card.starts_at + chrono::Duration::days(30);
        assert!(!card.has_ended(much_later));
        assert!(!card.is_live(card.starts_at));
        assert_eq!(
            Meeting::next_change([&card], card.starts_at - chrono::Duration::hours(1)),
            None
        );
    }

    const JOIN: &str = "https://teams.microsoft.com/l/meetup-join/x";

    #[test]
    fn a_card_joins_through_the_calendar_entry_with_the_same_key() {
        let mut card = meeting(None);
        card.calendar_key = Some("UID-1".into());
        card.starts_at += chrono::Duration::minutes(5);
        let mut entry = meeting(Some(JOIN));
        entry.calendar_key = Some("uid-1".into());
        let mut other = meeting(Some("https://teams.microsoft.com/other"));
        other.calendar_key = Some("uid-2".into());
        assert_eq!(card.join_url_from(&[other.clone(), entry]), Some(JOIN));
        assert_eq!(card.join_url_from(&[other]), None);
    }

    #[test]
    fn without_keys_a_card_matches_on_exact_start_and_end() {
        let card = meeting(None);
        let entry = meeting(Some(JOIN));
        assert_eq!(card.join_url_from(std::slice::from_ref(&entry)), Some(JOIN));
        let mut moved = entry.clone();
        moved.ends_at = moved.ends_at.map(|e| e + chrono::Duration::minutes(1));
        assert_eq!(card.join_url_from(&[moved]), None);
        let mut open_ended = meeting(None);
        open_ended.ends_at = None;
        let mut entry_open = entry;
        entry_open.ends_at = None;
        assert_eq!(open_ended.join_url_from(&[entry_open]), None);
    }

    #[test]
    fn a_card_keeps_its_own_link_and_never_borrows_an_unsafe_one() {
        let own = meeting(Some(JOIN));
        assert_eq!(own.join_url_from(&[]), Some(JOIN));
        let card = meeting(None);
        assert_eq!(card.join_url_from(&[meeting(Some("msteams:/l/x"))]), None);
    }

    #[test]
    fn a_meeting_with_no_known_end_is_neither_live_nor_ended() {
        let mut m = meeting(None);
        m.ends_at = None;
        let later = m.starts_at + chrono::Duration::hours(3);
        assert!(!m.is_live(later));
        assert!(!m.has_ended(later));
    }

    #[test]
    fn the_next_change_is_the_nearest_start_or_end_still_ahead() {
        let first = meeting(None);
        let mut second = meeting(None);
        second.starts_at += chrono::Duration::minutes(90);
        second.ends_at = None;
        let meetings = vec![first.clone(), second.clone()];
        let before = first.starts_at - chrono::Duration::minutes(1);
        assert_eq!(
            Meeting::next_change(&meetings, before),
            Some(first.starts_at)
        );
        assert_eq!(
            Meeting::next_change(&meetings, first.starts_at),
            first.ends_at
        );
        assert_eq!(
            Meeting::next_change(&meetings, first.ends_at.expect("end")),
            Some(second.starts_at)
        );
        assert_eq!(Meeting::next_change(&meetings, second.starts_at), None);
    }

    #[test]
    fn only_https_join_links_are_offered() {
        let https = "https://teams.microsoft.com/l/meetup-join/x";
        assert_eq!(meeting(Some(https)).safe_join_url(), Some(https));
        for unsafe_link in [
            "http://teams.microsoft.com/l/meetup-join/x",
            "file:///etc/passwd",
            "msteams:/l/meetup-join/x",
            "javascript:alert(1)",
            "https://",
            "https://user@evil.example/",
            "https://teams.microsoft.com/a b",
            "https://teams.microsoft.com/\nx",
        ] {
            assert_eq!(
                meeting(Some(unsafe_link)).safe_join_url(),
                None,
                "{unsafe_link:?}"
            );
        }
        assert_eq!(meeting(None).safe_join_url(), None);
    }

    #[test]
    fn a_meeting_is_live_from_its_start_until_its_end() {
        let m = meeting(None);
        assert!(!m.is_live(m.starts_at - chrono::Duration::seconds(1)));
        assert!(m.is_live(m.starts_at));
        let end = m.ends_at.expect("end");
        assert!(!m.is_live(end));
        assert!(m.has_ended(end));
    }

    #[test]
    fn meetings_debug_print_no_subject_or_link() {
        let printed = format!("{:?}", meeting(Some("https://teams.microsoft.com/secret")));
        assert!(!printed.contains("Quarterly"));
        assert!(!printed.contains("secret"));
    }

    #[test]
    fn an_untitled_meeting_still_has_a_title_to_show() {
        let mut m = meeting(None);
        m.title = "  ".into();
        assert_eq!(m.display_title(), "Meeting");
    }

    #[test]
    fn device_lists_debug_print_counts_not_names() {
        let devices = CallDevices {
            microphones: vec!["Alice's AirPods".into()],
            ..CallDevices::default()
        };
        let printed = format!("{devices:?}");
        assert!(!printed.contains("Alice"));
        assert!(printed.contains("microphones: 1"));
        assert_eq!(devices.of(DeviceKind::Microphone).len(), 1);
        assert!(!devices.is_empty());
        assert!(CallDevices::default().is_empty());
    }
}
