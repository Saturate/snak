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
