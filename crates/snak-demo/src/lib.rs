//! A fake workspace in memory. It lets the UI run with no account, and it
//! posts a message now and then so unread state and push updates get exercised.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use snak_chat::{
    Body, BoxFuture, CallDevices, CallId, ChatBackend, ChatError, Connector, Conversation,
    ConversationId, ConversationKind, DeviceKind, Event, Group, ImageRef, LoginPrompt, Me, Meeting,
    Mention, Message, MessageId, MessagesPage, PersonMatch, Profile, QuickReaction, Reaction,
    VideoFrame,
};
use tokio::sync::mpsc;

const ME_ID: &str = "me";
/// One picture in Maja's DM, so the image viewer can be tried offline.
const BOARD_URL: &str = "demo:board";
const BOARD: &[u8] = include_bytes!("../assets/board.jpg");
const ACTIVITY_EVERY: Duration = Duration::from_secs(40);
const DEMO_MEETING_URL: &str = "https://example.com/demo-meeting";
const SNAK_DEMO_CALL: &str = "SNAK_DEMO_CALL";
/// `SNAK_DEMO_CALL_ACTIVE=1` starts with a call to Maja already connected,
/// and `SNAK_DEMO_CAMERA=1` with the camera on in it, for screenshots of
/// the call view.
const SNAK_DEMO_CALL_ACTIVE: &str = "SNAK_DEMO_CALL_ACTIVE";
const SNAK_DEMO_CAMERA: &str = "SNAK_DEMO_CAMERA";
const DEMO_CALL_ID: &str = "demo-call";
/// The first of each is the system default.
const DEMO_MICROPHONES: [&str; 2] = ["MacBook Pro Microphone", "Studio USB Microphone"];
const DEMO_SPEAKERS: [&str; 3] = [
    "MacBook Pro Speakers",
    "Studio Headphones",
    "Meeting Room Display",
];
const DEMO_CAMERAS: [&str; 2] = ["FaceTime HD Camera", "Desk Camera"];
/// A speaker another app holds: switching to it in a call fails, so the
/// error path can be tried offline.
const DEMO_BUSY_SPEAKER: &str = "Meeting Room Display";
const DEMO_CALL_AFTER: Duration = Duration::from_secs(5);
const DEMO_RING_FOR: Duration = Duration::from_secs(30);
const DEMO_PICKS_UP_AFTER: Duration = Duration::from_secs(2);
const DEMO_CONNECTS_AFTER: Duration = Duration::from_millis(600);
const SOUND_TEST: &str = "Sound test";
/// The demo pages like a real service, so scrolling up has history to load.
const PAGE: usize = 20;
const QUICK_REACTIONS: &[QuickReaction] = &[
    QuickReaction {
        key: "like",
        emoji: "👍",
    },
    QuickReaction {
        key: "heart",
        emoji: "❤️",
    },
    QuickReaction {
        key: "laugh",
        emoji: "😆",
    },
    QuickReaction {
        key: "surprised",
        emoji: "😮",
    },
    QuickReaction {
        key: "sad",
        emoji: "😢",
    },
    QuickReaction {
        key: "angry",
        emoji: "😠",
    },
];

fn find_message<'a>(messages: &'a mut [Message], id: &MessageId) -> Option<&'a mut Message> {
    for message in messages {
        if &message.id == id {
            return Some(message);
        }
        if let Some(reply) = message.replies.iter_mut().find(|r| &r.id == id) {
            return Some(reply);
        }
    }
    None
}

/// Emoji picked outside the quick reactions are their own key here.
fn quick_emoji(key: &str) -> String {
    if !key.is_ascii() {
        return key.to_string();
    }
    QUICK_REACTIONS
        .iter()
        .find(|q| q.key == key)
        .map_or_else(|| format!(":{key}:"), |q| q.emoji.to_string())
}

struct Person {
    id: &'static str,
    name: &'static str,
    title: &'static str,
}

const PEOPLE: [Person; 5] = [
    Person {
        id: "maja",
        name: "Maja Holm",
        title: "Product Designer",
    },
    Person {
        id: "jonas",
        name: "Jonas Berg",
        title: "Backend Engineer",
    },
    Person {
        id: "sara",
        name: "Sara Lind",
        title: "Engineering Manager",
    },
    Person {
        id: "omar",
        name: "Omar Haddad",
        title: "Site Reliability Engineer",
    },
    Person {
        id: "ida",
        name: "Ida Kjær",
        title: "Frontend Engineer",
    },
];

fn person(id: &str) -> &'static str {
    PEOPLE
        .iter()
        .find(|p| p.id == id)
        .map_or("Someone", |p| p.name)
}

struct Thread {
    conversation: Conversation,
    messages: Vec<Message>,
}

struct State {
    threads: Vec<Thread>,
    meetings: Vec<Meeting>,
    next_id: u64,
    script_step: usize,
    unread_counts: HashMap<ConversationId, u32>,
}

impl State {
    fn thread(&mut self, id: &ConversationId) -> Option<&mut Thread> {
        self.threads.iter_mut().find(|t| &t.conversation.id == id)
    }

    fn new_id(&mut self) -> MessageId {
        self.next_id += 1;
        MessageId(format!("m{}", self.next_id))
    }
}

pub struct DemoBackend {
    me: Me,
    state: Mutex<State>,
    events: Mutex<Option<mpsc::Sender<Event>>>,
    video: RemoteVideo,
    cameras_on: Mutex<HashSet<CallId>>,
    /// Chosen devices by name; a kind left out uses the first of its list.
    devices: Mutex<HashMap<DeviceKind, String>>,
}

fn demo_devices(kind: DeviceKind) -> &'static [&'static str] {
    match kind {
        DeviceKind::Microphone => &DEMO_MICROPHONES,
        DeviceKind::Speaker => &DEMO_SPEAKERS,
        DeviceKind::Camera => &DEMO_CAMERAS,
    }
}

fn env_is_on(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

/// The newest far-end picture of each call with video, shared with the
/// tasks that draw them. A call's entry going away stops its task.
type RemoteVideo = Arc<Mutex<HashMap<CallId, Option<VideoFrame>>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl DemoBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Where in its list the device of `kind` in use sits: the chosen one,
    /// or the default (0) when none is chosen or the choice isn't plugged in.
    fn device_in_use(&self, kind: DeviceKind) -> usize {
        lock(&self.devices)
            .get(&kind)
            .and_then(|name| demo_devices(kind).iter().position(|d| d == name))
            .unwrap_or(0)
    }

    fn post<'a>(
        &'a self,
        id: &'a ConversationId,
        reply_to: Option<&'a MessageId>,
        html: String,
    ) -> BoxFuture<'a, ()> {
        let mut state = self.state();
        let message_id = state.new_id();
        let result = match state.thread(id) {
            None => Err(ChatError::Other(format!("no conversation {}", id.0))),
            Some(thread) => {
                let new = message(message_id, ME_ID, Utc::now(), &html);
                match reply_to {
                    Some(root) => match thread.messages.iter_mut().find(|m| &m.id == root) {
                        Some(post) => post.replies.push(new),
                        None => {
                            return Box::pin(async {
                                Err(ChatError::Other("no such post".into()))
                            });
                        }
                    },
                    None => thread.messages.push(new),
                }
                thread.conversation.last_activity = Some(Utc::now());
                thread.conversation.preview = Some(preview(ME_ID, &html));
                Ok(())
            }
        };
        Box::pin(async move { result })
    }

    // A poisoned lock only means a panic elsewhere; the data is still usable.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn with_message(
        &self,
        conversation: &ConversationId,
        id: &MessageId,
        change: impl FnOnce(&mut Message),
    ) -> Result<(), ChatError> {
        let mut state = self.state();
        let thread = state
            .thread(conversation)
            .ok_or_else(|| ChatError::Other(format!("no conversation {}", conversation.0)))?;
        let found = find_message(&mut thread.messages, id)
            .ok_or_else(|| ChatError::Other("no such message".into()))?;
        change(found);
        Ok(())
    }

    fn events(&self) -> Option<mpsc::Sender<Event>> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Posts the next scripted message; returns where it landed.
    fn simulate_activity(&self) -> Option<ConversationId> {
        const SCRIPT: [(&str, &str, &str); 4] = [
            ("dm-maja", "maja", "<p>Got a minute after lunch?</p>"),
            (
                "eng-backend",
                "omar",
                "<p>Deploy to staging is green 🚀</p>",
            ),
            (
                "cx-alpha",
                "ida",
                "<p>Customer signed off on <b>phase 2</b>.</p>",
            ),
            (
                "grp-launch",
                "jonas",
                "<p>Moved the launch sync to 14:00.</p>",
            ),
        ];
        let mut state = self.state();
        // Played once: looping posted the same lines again every few minutes.
        let (conversation, author, html) = *SCRIPT.get(state.script_step)?;
        state.script_step += 1;
        let id = state.new_id();
        let id_conv = ConversationId(conversation.into());
        *state.unread_counts.entry(id_conv.clone()).or_default() += 1;
        let thread = state.thread(&id_conv)?;
        thread.messages.push(message(id, author, Utc::now(), html));
        thread.conversation.unread = true;
        thread.conversation.last_activity = Some(Utc::now());
        thread.conversation.preview = Some(preview(author, html));
        Some(id_conv)
    }
}

impl Default for DemoBackend {
    fn default() -> Self {
        Self {
            me: Me {
                id: ME_ID.into(),
                display_name: "Demo User".into(),
            },
            state: Mutex::new(seed(Utc::now())),
            events: Mutex::new(None),
            video: RemoteVideo::default(),
            cameras_on: Mutex::new(HashSet::new()),
            devices: Mutex::new(HashMap::new()),
        }
        .with_connected_call()
    }
}

impl ChatBackend for DemoBackend {
    fn me(&self) -> &Me {
        &self.me
    }

    fn quick_reactions(&self) -> &'static [QuickReaction] {
        QUICK_REACTIONS
    }

    fn emoji_reaction_key(&self, emoji: &str, _name: &str) -> Option<String> {
        Some(emoji.to_string())
    }

    fn react<'a>(
        &'a self,
        id: &'a ConversationId,
        message: &'a MessageId,
        key: &'a str,
    ) -> BoxFuture<'a, ()> {
        let result = self.with_message(id, message, |m| {
            m.set_my_reaction(key, &quick_emoji(key), true)
        });
        Box::pin(async move { result })
    }

    fn unreact<'a>(
        &'a self,
        id: &'a ConversationId,
        message: &'a MessageId,
        key: &'a str,
    ) -> BoxFuture<'a, ()> {
        let result = self.with_message(id, message, |m| {
            m.set_my_reaction(key, &quick_emoji(key), false)
        });
        Box::pin(async move { result })
    }

    fn conversations(&self) -> BoxFuture<'_, Vec<Conversation>> {
        let list = self
            .state()
            .threads
            .iter()
            .map(|t| t.conversation.clone())
            .collect();
        Box::pin(async move { Ok(list) })
    }

    fn messages<'a>(&'a self, id: &'a ConversationId) -> BoxFuture<'a, MessagesPage> {
        let mut state = self.state();
        state.unread_counts.remove(id);
        let result = match state.thread(id) {
            Some(thread) => {
                // Opening a conversation reads it, as it would in a real client.
                thread.conversation.unread = false;
                let start = thread.messages.len().saturating_sub(PAGE);
                Ok(MessagesPage {
                    messages: thread.messages[start..].to_vec(),
                    older: older_cursor(&thread.messages, start),
                })
            }
            None => Err(ChatError::Other(format!("no conversation {}", id.0))),
        };
        Box::pin(async move { result })
    }

    fn older_messages<'a>(
        &'a self,
        id: &'a ConversationId,
        older: &'a str,
    ) -> BoxFuture<'a, MessagesPage> {
        let result = match self.state().thread(id) {
            Some(thread) => {
                // The cursor is the id of the page's oldest message.
                let Some(end) = thread.messages.iter().position(|m| m.id.0 == older) else {
                    return Box::pin(async {
                        Err(ChatError::Other("stale older-messages cursor".into()))
                    });
                };
                let start = end.saturating_sub(PAGE);
                Ok(MessagesPage {
                    messages: thread.messages[start..end].to_vec(),
                    older: older_cursor(&thread.messages, start),
                })
            }
            None => Err(ChatError::Other(format!("no conversation {}", id.0))),
        };
        Box::pin(async move { result })
    }

    fn send<'a>(
        &'a self,
        id: &'a ConversationId,
        reply_to: Option<&'a MessageId>,
        text: &'a str,
    ) -> BoxFuture<'a, ()> {
        let html = format!("<p>{}</p>", escape(text).replace('\n', "<br>"));
        self.post(id, reply_to, html)
    }

    fn send_html<'a>(
        &'a self,
        id: &'a ConversationId,
        reply_to: Option<&'a MessageId>,
        html: &'a str,
        _text: &'a str,
        _mentions: &'a [Mention],
    ) -> BoxFuture<'a, ()> {
        self.post(id, reply_to, html.to_string())
    }

    fn mention_html(&self, _index: usize, mention: &Mention) -> String {
        format!(
            "<a href=\"snak://mention/{}\">@{}</a>",
            escape(&mention.person),
            escape(&mention.display)
        )
    }

    fn members<'a>(&'a self, id: &'a ConversationId) -> BoxFuture<'a, Vec<PersonMatch>> {
        let mut state = self.state();
        let authors: HashSet<String> = state
            .thread(id)
            .map(|thread| {
                thread
                    .messages
                    .iter()
                    .flat_map(|m| std::iter::once(m).chain(m.replies.iter()))
                    .filter_map(|m| m.author_id.clone())
                    .chain(id.0.strip_prefix("dm-").map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let found = PEOPLE
            .iter()
            .filter(|p| authors.contains(p.id))
            .map(|p| PersonMatch {
                id: p.id.into(),
                name: p.name.into(),
                detail: Some(p.title.into()),
            })
            .collect();
        Box::pin(async move { Ok(found) })
    }

    fn mark_read<'a>(&'a self, id: &'a ConversationId) -> BoxFuture<'a, ()> {
        let mut state = self.state();
        state.unread_counts.remove(id);
        if let Some(thread) = state.thread(id) {
            thread.conversation.unread = false;
        }
        Box::pin(async { Ok(()) })
    }

    fn unread_count<'a>(&'a self, id: &'a ConversationId) -> BoxFuture<'a, Option<u32>> {
        let count = self.state().unread_counts.get(id).copied();
        Box::pin(async move { Ok(count) })
    }

    fn image<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Vec<u8>> {
        let result = match url {
            BOARD_URL => Ok(BOARD.to_vec()),
            _ => Err(ChatError::Other(format!("the demo has no image {url}"))),
        };
        Box::pin(async move { result })
    }

    fn person(&self, key: &str) -> BoxFuture<'_, Option<Profile>> {
        // Keys are a person id from a message's author, or their DM's id.
        let id = key.strip_prefix("dm-").unwrap_or(key);
        let profile = PEOPLE.iter().find(|p| p.id == id).map(|p| {
            let dm = ConversationId(format!("dm-{}", p.id));
            Profile {
                display_name: p.name.to_string(),
                photo: None,
                mail: Some(format!("{}@example.com", p.id)),
                job_title: Some(p.title.to_string()),
                phones: Vec::new(),
                dm: self.state().thread(&dm).is_some().then_some(dm),
            }
        });
        Box::pin(async move { Ok(profile) })
    }

    fn call_url(&self, id: &ConversationId) -> Option<String> {
        let state = self.state();
        let thread = state.threads.iter().find(|t| &t.conversation.id == id)?;
        (!thread.conversation.is_channel()).then(|| "https://example.com/demo-call".to_string())
    }

    fn answer_url(&self, _call: &CallId) -> Option<String> {
        Some("https://example.com/demo-call".into())
    }

    fn calls_in_app(&self) -> bool {
        true
    }

    fn place_call<'a>(&'a self, conversation: &'a ConversationId) -> BoxFuture<'a, CallId> {
        let mut state = self.state();
        let call = CallId(format!("demo-out-{}", state.new_id().0));
        let with = match state.thread(conversation) {
            Some(thread) if !thread.conversation.is_channel() => thread.conversation.title.clone(),
            Some(_) => {
                return Box::pin(async {
                    Err(ChatError::Other("channels can't be called".into()))
                });
            }
            None => {
                let missing = format!("no conversation {}", conversation.0);
                return Box::pin(async move { Err(ChatError::Other(missing)) });
            }
        };
        drop(state);
        let events = self.events();
        let video = self.video.clone();
        Box::pin(async move {
            connect_later(events, call.clone(), with, DEMO_PICKS_UP_AFTER, Some(video));
            Ok(call)
        })
    }

    fn offers_sound_test(&self) -> bool {
        true
    }

    fn place_sound_test_call(&self) -> BoxFuture<'_, CallId> {
        let call = CallId(format!("demo-sound-test-{}", self.state().new_id().0));
        let events = self.events();
        Box::pin(async move {
            connect_later(
                events,
                call.clone(),
                SOUND_TEST.into(),
                DEMO_CONNECTS_AFTER,
                None,
            );
            Ok(call)
        })
    }

    fn answer<'a>(&'a self, call: &'a CallId) -> BoxFuture<'a, ()> {
        let events = self.events();
        let call = call.clone();
        let video = self.video.clone();
        Box::pin(async move {
            connect_later(
                events,
                call,
                person("maja").to_string(),
                DEMO_CONNECTS_AFTER,
                Some(video),
            );
            Ok(())
        })
    }

    fn decline<'a>(&'a self, _call: &'a CallId) -> BoxFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn video_in_calls(&self) -> bool {
        true
    }

    fn set_camera<'a>(&'a self, call: &'a CallId, on: bool) -> BoxFuture<'a, ()> {
        let mut cameras = lock(&self.cameras_on);
        if on {
            cameras.insert(call.clone());
        } else {
            cameras.remove(call);
        }
        Box::pin(async { Ok(()) })
    }

    fn remote_video(&self, call: &CallId) -> Option<VideoFrame> {
        lock(&self.video).get(call).cloned().flatten()
    }

    fn local_video(&self, call: &CallId) -> Option<VideoFrame> {
        let camera = self.device_in_use(DeviceKind::Camera);
        lock(&self.cameras_on)
            .contains(call)
            .then(|| demo_self_view(camera))
    }

    fn list_devices(&self) -> BoxFuture<'_, CallDevices> {
        let names = |kind| demo_devices(kind).iter().map(|d| d.to_string()).collect();
        let devices = CallDevices {
            microphones: names(DeviceKind::Microphone),
            speakers: names(DeviceKind::Speaker),
            cameras: names(DeviceKind::Camera),
        };
        Box::pin(async move { Ok(devices) })
    }

    fn set_device<'a>(&'a self, kind: DeviceKind, name: Option<&'a str>) -> BoxFuture<'a, ()> {
        let in_call = !lock(&self.video).is_empty();
        if in_call && kind == DeviceKind::Speaker && name == Some(DEMO_BUSY_SPEAKER) {
            return Box::pin(async {
                Err(ChatError::Other(
                    "that speaker didn't open: another app is using it".into(),
                ))
            });
        }
        let mut devices = lock(&self.devices);
        match name {
            Some(name) => devices.insert(kind, name.to_string()),
            None => devices.remove(&kind),
        };
        Box::pin(async { Ok(()) })
    }

    fn connected_call(&self) -> Option<(CallId, String)> {
        env_is_on(SNAK_DEMO_CALL_ACTIVE)
            .then(|| (CallId(DEMO_CALL_ID.into()), person("maja").to_string()))
    }

    fn hang_up<'a>(&'a self, call: &'a CallId) -> BoxFuture<'a, ()> {
        lock(&self.video).remove(call);
        lock(&self.cameras_on).remove(call);
        let events = self.events();
        let ended = Event::CallEnded(call.clone());
        Box::pin(async move {
            if let Some(events) = events {
                events.send(ended).await.ok();
            }
            Ok(())
        })
    }

    fn set_muted<'a>(&'a self, _call: &'a CallId, _muted: bool) -> BoxFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn upcoming_meetings(&self) -> BoxFuture<'_, Vec<Meeting>> {
        let now = Utc::now();
        let meetings = self
            .state()
            .meetings
            .iter()
            .filter(|m| !m.has_ended(now))
            .cloned()
            .collect();
        Box::pin(async move { Ok(meetings) })
    }

    fn search_people<'a>(&'a self, query: &'a str) -> BoxFuture<'a, Vec<PersonMatch>> {
        let query = query.trim().to_lowercase();
        let found = PEOPLE
            .iter()
            .filter(|p| !query.is_empty() && p.name.to_lowercase().contains(&query))
            .map(|p| PersonMatch {
                id: p.id.into(),
                name: p.name.into(),
                detail: Some(p.title.into()),
            })
            .collect();
        Box::pin(async move { Ok(found) })
    }

    fn open_direct_chat<'a>(&'a self, person: &'a str) -> BoxFuture<'a, ConversationId> {
        let result = PEOPLE
            .iter()
            .find(|p| p.id == person)
            .map(|p| {
                let id = ConversationId(format!("dm-{}", p.id));
                let mut state = self.state();
                if state.thread(&id).is_none() {
                    state.threads.push(Thread {
                        conversation: Conversation {
                            id: id.clone(),
                            kind: ConversationKind::Direct,
                            title: p.name.into(),
                            unread: false,
                            muted: false,
                            last_activity: None,
                            preview: None,
                            service_hidden: false,
                        },
                        messages: Vec::new(),
                    });
                }
                id
            })
            .ok_or_else(|| ChatError::Other("No such person".into()));
        Box::pin(async move { result })
    }

    fn subscribe(self: Arc<Self>) -> mpsc::Receiver<Event> {
        let (tx, rx) = mpsc::channel(16);
        *self.events.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
        let weak = Arc::downgrade(&self);
        tokio::spawn(async move {
            if tx.send(Event::Connected).await.is_err() {
                return;
            }
            if let Some(after) = demo_call_after() {
                tokio::spawn(ring_once(tx.clone(), after));
            }
            if let Some(backend) = weak.upgrade() {
                backend.start_connected_call();
            }
            // A still workspace for screenshots: nothing arrives mid-capture.
            // Waiting forever with `tx` in scope keeps the stream open, so the
            // app still reads as live.
            if std::env::var_os("SNAK_DEMO_STILL").is_some() {
                std::future::pending::<()>().await;
            }
            loop {
                tokio::time::sleep(ACTIVITY_EVERY).await;
                let Some(backend) = weak.upgrade() else {
                    return;
                };
                let Some(changed) = backend.simulate_activity() else {
                    continue;
                };
                let delivered = tx.send(Event::MessagesChanged(changed, None)).await.is_ok()
                    && tx.send(Event::ConversationsChanged).await.is_ok();
                if !delivered {
                    return;
                }
            }
        });
        rx
    }
}

impl DemoBackend {
    /// With `SNAK_DEMO_CALL_ACTIVE=1`, sets up the call
    /// [`ChatBackend::connected_call`] names before the app can ask about
    /// it, with the camera on when `SNAK_DEMO_CAMERA=1`, so the app's
    /// camera button and self-view agree from the start.
    fn with_connected_call(self) -> Self {
        if let Some((call, _)) = self.connected_call() {
            if env_is_on(SNAK_DEMO_CAMERA) {
                lock(&self.cameras_on).insert(call.clone());
            }
            lock(&self.video).insert(call, None);
        }
        self
    }

    /// Starts drawing the far end of the connected call, if there is one.
    fn start_connected_call(&self) {
        if let Some((call, _)) = self.connected_call() {
            tokio::spawn(draw_far_end(self.video.clone(), call));
        }
    }
}

/// Reports `call` as connected after `after`, the way a service would once
/// the other side picks up.
fn connect_later(
    events: Option<mpsc::Sender<Event>>,
    call: CallId,
    with: String,
    after: Duration,
    video: Option<RemoteVideo>,
) {
    let Some(events) = events else {
        return;
    };
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        if let Some(video) = &video {
            lock(video).insert(call.clone(), None);
        }
        let connected = Event::CallConnected {
            call: call.clone(),
            with,
        };
        if events.send(connected).await.is_err() {
            return;
        }
        if let Some(video) = video {
            draw_far_end(video, call).await;
        }
    });
}

const DEMO_VIDEO_WIDTH: u32 = 320;
const DEMO_VIDEO_HEIGHT: u32 = 180;
const DEMO_VIDEO_EVERY: Duration = Duration::from_millis(66);
const DEMO_SQUARE: u32 = 40;

/// The far end's camera: a moving square on a gradient, until the call's
/// entry is removed or the backend goes away.
async fn draw_far_end(video: RemoteVideo, call: CallId) {
    let video = Arc::downgrade(&video);
    let mut sequence = 0u64;
    loop {
        sequence += 1;
        let frame = demo_frame(sequence);
        let Some(video) = video.upgrade() else {
            return;
        };
        match lock(&video).get_mut(&call) {
            Some(slot) => *slot = Some(frame),
            None => return,
        }
        drop(video);
        tokio::time::sleep(DEMO_VIDEO_EVERY).await;
    }
}

fn demo_frame(sequence: u64) -> VideoFrame {
    let (w, h) = (DEMO_VIDEO_WIDTH, DEMO_VIDEO_HEIGHT);
    let travel = u64::from(w - DEMO_SQUARE);
    let step = sequence * 4 % (2 * travel);
    let left = u32::try_from(if step < travel {
        step
    } else {
        2 * travel - step
    })
    .unwrap_or(0);
    let top = (h - DEMO_SQUARE) / 2;
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let in_square =
                (left..left + DEMO_SQUARE).contains(&x) && (top..top + DEMO_SQUARE).contains(&y);
            let (b, g, r) = if in_square {
                (0x3c, 0xc8, 0xf0)
            } else {
                ((x * 255 / w) as u8, 0x30, (y * 255 / h) as u8)
            };
            bgra.extend_from_slice(&[b, g, r, 0xff]);
        }
    }
    VideoFrame {
        width: w,
        height: h,
        bgra: bgra.into(),
        sequence,
    }
}

const DEMO_SELF_VIEW_WIDTH: u32 = 128;
const DEMO_SELF_VIEW_HEIGHT: u32 = 72;

/// Background of the self-view per demo camera, as BGR: teal, then plum.
const DEMO_CAMERA_BACKGROUNDS: [(u8, u8, u8); 2] = [(0x80, 0x70, 0x20), (0x70, 0x30, 0x68)];

/// The user's own camera as the camera sends it: a pale head and
/// shoulders, with a yellow lamp on the picture's left so a mirrored
/// self-view shows. Each camera has its own background and keeps one
/// sequence number, so switching cameras changes the picture.
fn demo_self_view(camera: usize) -> VideoFrame {
    let (w, h) = (DEMO_SELF_VIEW_WIDTH, DEMO_SELF_VIEW_HEIGHT);
    let head = (i64::from(w / 2), i64::from(h * 2 / 5), i64::from(h / 5));
    let lamp = (i64::from(w / 8), i64::from(h / 4), i64::from(h / 8));
    let background = DEMO_CAMERA_BACKGROUNDS[camera % DEMO_CAMERA_BACKGROUNDS.len()];
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = (i64::from(x) - head.0, i64::from(y) - head.1);
            let in_head = dx * dx + dy * dy <= head.2 * head.2;
            let in_shoulders = y > h * 7 / 10 && dx.abs() < i64::from(w / 4);
            let (lx, ly) = (i64::from(x) - lamp.0, i64::from(y) - lamp.1);
            let in_lamp = lx * lx + ly * ly <= lamp.2 * lamp.2;
            let (b, g, r) = if in_head || in_shoulders {
                (0xc8, 0xd8, 0xf0)
            } else if in_lamp {
                (0x30, 0xd0, 0xf8)
            } else {
                background
            };
            bgra.extend_from_slice(&[b, g, r, 0xff]);
        }
    }
    VideoFrame {
        width: w,
        height: h,
        bgra: bgra.into(),
        sequence: 1 + camera as u64,
    }
}

/// `SNAK_DEMO_CALL=<seconds>` rings once that long after connecting
/// (5 when the value isn't a number), for building the call UI offline.
fn demo_call_after() -> Option<Duration> {
    let value = std::env::var(SNAK_DEMO_CALL).ok()?;
    Some(
        value
            .trim()
            .parse()
            .map_or(DEMO_CALL_AFTER, Duration::from_secs),
    )
}

async fn ring_once(tx: mpsc::Sender<Event>, after: Duration) {
    tokio::time::sleep(after).await;
    let call = CallId(DEMO_CALL_ID.into());
    let ringing = Event::IncomingCall {
        call: call.clone(),
        caller: "Maja Holm".into(),
        group: false,
    };
    if tx.send(ringing).await.is_ok() {
        tokio::time::sleep(DEMO_RING_FOR).await;
        tx.send(Event::CallStopped(call)).await.ok();
    }
}

/// Signs straight in; there is nothing to authenticate.
pub struct DemoConnector;

impl Connector for DemoConnector {
    fn service_name(&self) -> &str {
        "Demo workspace"
    }

    fn restore(&self) -> BoxFuture<'_, Option<Arc<dyn ChatBackend>>> {
        Box::pin(async {
            let backend: Arc<dyn ChatBackend> = Arc::new(DemoBackend::default());
            Ok(Some(backend))
        })
    }

    fn start_login(&self) -> BoxFuture<'_, LoginPrompt> {
        Box::pin(async {
            Ok(LoginPrompt {
                code: "DEMO".into(),
                url: "https://example.com".into(),
                handle: String::default(),
                expires_in_secs: 600,
                poll_interval_secs: 1,
            })
        })
    }

    fn finish_login<'a>(&'a self, _: &'a LoginPrompt) -> BoxFuture<'a, Arc<dyn ChatBackend>> {
        Box::pin(async {
            let backend: Arc<dyn ChatBackend> = Arc::new(DemoBackend::default());
            Ok(backend)
        })
    }

    fn sign_out(&self) {}

    fn set_credential_storage(&self, _: snak_chat::CredentialStorage) -> BoxFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// The cursor for the page starting at `start`: the id of the message
/// before it, if the history runs deeper.
fn older_cursor(messages: &[Message], start: usize) -> Option<String> {
    start
        .checked_sub(1)
        .and_then(|older| messages.get(older))
        .map(|m| m.id.0.clone())
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn preview(author: &str, html: &str) -> String {
    let mut text = String::default();
    let mut tag: Option<String> = None;
    for c in html.chars() {
        match (c, tag.as_mut()) {
            ('<', None) => tag = Some(String::new()),
            ('>', Some(name)) => {
                // Block ends separate words, or "<li>a</li><li>b</li>" reads "ab".
                let closes_block = ["/p", "/li", "/div", "/pre", "br"]
                    .iter()
                    .any(|t| name.starts_with(t));
                if closes_block && !text.ends_with(' ') {
                    text.push(' ');
                }
                tag = None;
            }
            (c, Some(name)) => name.push(c),
            (c, None) => text.push(c),
        }
    }
    let name = if author == ME_ID {
        "You"
    } else {
        person(author)
    };
    format!("{name}: {}", text.trim())
}

fn message(id: MessageId, author: &str, at: DateTime<Utc>, html: &str) -> Message {
    Message {
        id,
        author: if author == ME_ID {
            "Demo User".into()
        } else {
            person(author).into()
        },
        author_id: Some(author.into()),
        sent_at: Some(at),
        body: Body::Html(html.into()),
        edited: false,
        reactions: Vec::new(),
        images: Vec::new(),
        replies: Vec::new(),
        pending: false,
        mentions_me: false,
    }
}

/// A day of meetings around `now`: one running, one later today with a
/// link, one without a link, and one tomorrow.
fn demo_meetings(now: DateTime<Utc>) -> Vec<Meeting> {
    const SLOT_SECS: i64 = 15 * 60;
    let slot =
        DateTime::from_timestamp(now.timestamp() - now.timestamp() % SLOT_SECS, 0).unwrap_or(now);
    let minutes = chrono::Duration::minutes;
    let meeting = |id: &str, title: &str, start: i64, length: i64, link: bool| Meeting {
        id: id.into(),
        title: title.into(),
        starts_at: slot + minutes(start),
        ends_at: Some(slot + minutes(start + length)),
        join_url: link.then(|| DEMO_MEETING_URL.to_string()),
        calendar_key: Some(format!("demo-{id}")),
        series_times: false,
    };
    vec![
        meeting("standup", "Backend standup", 0, 15, true),
        meeting(
            "incident-review",
            "Incident review: order timeouts",
            60,
            30,
            true,
        ),
        meeting("lunch", "Lunch with Ida", 150, 45, false),
        meeting(
            "release-planning",
            "Release 4.3 planning",
            22 * 60,
            60,
            true,
        ),
    ]
}

fn seed(now: DateTime<Utc>) -> State {
    let mut next_id = 0;
    let mut id = || {
        next_id += 1;
        MessageId(format!("m{next_id}"))
    };
    let ago = |minutes: i64| now - chrono::Duration::minutes(minutes);

    let channel = |id: &str, group: &str, title: &str| Conversation {
        id: ConversationId(id.into()),
        kind: ConversationKind::Channel {
            group: Group {
                id: group.to_lowercase().replace(' ', "-"),
                name: group.into(),
            },
        },
        title: title.into(),
        unread: false,
        muted: false,
        last_activity: None,
        preview: None,
        service_hidden: false,
    };
    let chat = |id: &str, kind: ConversationKind, title: &str| Conversation {
        id: ConversationId(id.into()),
        kind,
        title: title.into(),
        unread: false,
        muted: false,
        last_activity: None,
        preview: None,
        service_hidden: false,
    };

    let mut releases_post = message(
        id(),
        "omar",
        ago(300),
        "<p><b>Release 4.2</b> is cut. Notes: <a href=\"https://example.com/notes\">release notes</a></p>",
    );
    releases_post.reactions = vec![
        Reaction {
            key: "partypopper".into(),
            emoji: "🎉".into(),
            count: 4,
            mine: false,
        },
        Reaction {
            key: "like".into(),
            emoji: "👍".into(),
            count: 2,
            mine: true,
        },
    ];
    releases_post.replies = vec![
        message(
            id(),
            "maja",
            ago(290),
            "<p>Nice. Are the migration steps in there?</p>",
        ),
        message(id(), "omar", ago(285), "<p>Yes, section 3.</p>"),
    ];

    let mut backend_post = message(
        id(),
        "jonas",
        ago(95),
        "<p>Seeing timeouts on <code>/orders</code> since this morning. Anyone else?</p>",
    );
    backend_post.replies = vec![
        message(
            id(),
            "omar",
            ago(90),
            "<p>The pool size dropped to 10 in the last config change.</p>",
        ),
        message(
            id(),
            "jonas",
            ago(88),
            "<p>That's it, thanks. Reverting.</p>",
        ),
        message(
            id(),
            "sara",
            ago(60),
            "<p>Reverted and verified on staging.</p>",
        ),
    ];

    backend_post.reactions = vec![Reaction {
        key: "pray".into(),
        emoji: "🙏".into(),
        count: 2,
        mine: false,
    }];
    let mut deploy_post = message(
        id(),
        "ida",
        ago(180),
        "<p>Heads up: the new order queue goes to <b>staging</b> at 14:00. Shout if you have anything in flight.</p>",
    );
    deploy_post.reactions = vec![Reaction {
        key: "like".into(),
        emoji: "👍".into(),
        count: 3,
        mine: false,
    }];
    // The markup Teams sends for a code block: the language on the <pre>,
    // <br> between lines.
    let repro_post = message(
        id(),
        "sara",
        ago(40),
        "<p>Repro for the pool exhaustion, in case it comes back:</p>\
         <pre class=\"language-bash\"><code>for i in $(seq 50); do<br>\
         &nbsp;&nbsp;curl -s -o /dev/null -w '%{time_total}\\n' \\<br>\
         &nbsp;&nbsp;&nbsp;&nbsp;https://staging.example.com/orders &amp;<br>\
         done<br>wait</code></pre>",
    );
    let mut review_post = message(
        id(),
        "omar",
        ago(12),
        "<p><a href=\"snak://mention/0\">@Demo User</a> could you look at the pool-size alert before we merge? \
         It pages at 80% for five minutes.</p>",
    );
    review_post.mentions_me = true;
    let meetings = demo_meetings(now);
    let mut review_meeting = message(id(), "jonas", ago(30), "");
    review_meeting.body = Body::Meeting(Box::new(Meeting {
        id: "review-card".into(),
        join_url: None,
        ..meetings[1].clone()
    }));

    // Enough backlog in #general that scrolling up has pages to load.
    let mut backlog: Vec<Message> = (1..=3 * PAGE)
        .map(|n| {
            let author = &PEOPLE[n % PEOPLE.len()];
            message(
                id(),
                author.id,
                ago(1440 + 60 * (3 * PAGE - n) as i64),
                &format!("<p>Old message {n}, from the backlog.</p>"),
            )
        })
        .collect();
    backlog.push(message(
        id(),
        "sara",
        ago(1440),
        "<p>Welcome Ida, who joins the platform team today 👋</p>",
    ));

    let mut threads = vec![
        Thread {
            conversation: channel("eng-general", "Engineering", "general"),
            messages: backlog,
        },
        Thread {
            conversation: channel("eng-backend", "Engineering", "backend"),
            messages: vec![
                deploy_post,
                backend_post,
                repro_post,
                review_meeting,
                review_post,
            ],
        },
        Thread {
            conversation: channel("eng-releases", "Engineering", "releases"),
            messages: vec![releases_post],
        },
        Thread {
            conversation: channel("cx-general", "Customer X", "general"),
            messages: vec![message(
                id(),
                "ida",
                ago(2000),
                "<p>Kickoff deck is in the files tab.</p>",
            )],
        },
        Thread {
            conversation: channel("cx-alpha", "Customer X", "project-alpha"),
            messages: vec![message(
                id(),
                "maja",
                ago(45),
                "<ul><li>Scope agreed</li><li>Estimate due Friday</li></ul>",
            )],
        },
        Thread {
            conversation: chat("dm-maja", ConversationKind::Direct, "Maja Holm"),
            messages: vec![
                message(
                    id(),
                    "maja",
                    ago(30),
                    "<p>Did you see the estimate for alpha?</p>",
                ),
                message(
                    id(),
                    "maja",
                    ago(29),
                    "<p>I think we're low on testing hours.</p>",
                ),
                message(id(), ME_ID, ago(20), "<p>Agreed, let's add a week.</p>"),
                Message {
                    images: vec![ImageRef {
                        url: BOARD_URL.into(),
                        width: Some(960.),
                        height: Some(673.),
                    }],
                    ..message(
                        id(),
                        "maja",
                        ago(15),
                        "<p>Here's where the board is at.</p>",
                    )
                },
            ],
        },
        Thread {
            conversation: chat("dm-jonas", ConversationKind::Direct, "Jonas Berg"),
            messages: vec![message(id(), "jonas", ago(400), "<p>Lunch tomorrow?</p>")],
        },
        Thread {
            conversation: chat("grp-launch", ConversationKind::Group, "Jonas, Sara, Omar"),
            messages: vec![message(
                id(),
                "sara",
                ago(120),
                "<p>Launch checklist updated.</p>",
            )],
        },
    ];

    let unread: HashMap<&str, bool> = [
        ("eng-backend", true),
        ("cx-alpha", true),
        ("dm-maja", false),
        ("grp-launch", true),
    ]
    .into();
    for thread in &mut threads {
        let latest = thread
            .messages
            .iter()
            .flat_map(|m| std::iter::once(m).chain(m.replies.iter()))
            .max_by_key(|m| m.sent_at);
        if let Some(latest) = latest {
            thread.conversation.last_activity = latest.sent_at;
            if let Body::Html(html) = &latest.body {
                thread.conversation.preview =
                    Some(preview(latest.author_id.as_deref().unwrap_or(""), html));
            }
        }
        thread.conversation.unread = unread
            .get(thread.conversation.id.0.as_str())
            .copied()
            .unwrap_or(false);
    }

    let unread_counts = [("eng-backend", 3), ("cx-alpha", 24), ("grp-launch", 1)]
        .into_iter()
        .map(|(id, n)| (ConversationId(id.into()), n))
        .collect();

    State {
        threads,
        meetings,
        next_id: 1000,
        script_step: 0,
        unread_counts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn next_call_event(events: &mut mpsc::Receiver<Event>) -> Event {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .expect("call event within 5 s")
                .expect("event stream stays open");
            if matches!(event, Event::CallConnected { .. } | Event::CallEnded(_)) {
                return event;
            }
        }
    }

    fn run<T>(test: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(test)
    }

    #[test]
    fn answering_a_demo_call_connects_it_with_the_caller() {
        run(async {
            let backend = Arc::new(DemoBackend::default());
            let mut events = backend.clone().subscribe();
            let call = CallId("demo-call".into());
            backend.answer(&call).await.expect("answers");
            match next_call_event(&mut events).await {
                Event::CallConnected {
                    call: connected,
                    with,
                } => {
                    assert_eq!(connected, call);
                    assert_eq!(with, "Maja Holm");
                }
                other => panic!("expected CallConnected, got {other:?}"),
            }
        });
    }

    #[test]
    fn placing_a_call_connects_and_hanging_up_ends_it() {
        run(async {
            let backend = Arc::new(DemoBackend::default());
            let mut events = backend.clone().subscribe();
            let call = backend
                .place_call(&ConversationId("dm-maja".into()))
                .await
                .expect("places");
            let first = next_call_event(&mut events).await;
            assert!(matches!(first, Event::CallConnected { call: ref c, .. } if *c == call));
            backend.hang_up(&call).await.expect("hangs up");
            let ended = next_call_event(&mut events).await;
            assert!(matches!(ended, Event::CallEnded(ref c) if *c == call));
        });
    }

    #[test]
    fn a_connected_call_streams_moving_frames_until_hung_up() {
        run(async {
            let backend = Arc::new(DemoBackend::default());
            let mut events = backend.clone().subscribe();
            let call = backend
                .place_call(&ConversationId("dm-maja".into()))
                .await
                .expect("places");
            next_call_event(&mut events).await;
            tokio::time::sleep(DEMO_VIDEO_EVERY * 2).await;
            let first = backend.remote_video(&call).expect("a frame");
            assert_eq!((first.width, first.height), (320, 180));
            assert_eq!(first.bgra.len(), 320 * 180 * 4);
            tokio::time::sleep(DEMO_VIDEO_EVERY * 3).await;
            let later = backend.remote_video(&call).expect("a frame");
            assert!(later.sequence > first.sequence);
            assert_ne!(later.bgra, first.bgra);
            backend.hang_up(&call).await.expect("hangs up");
            assert!(backend.remote_video(&call).is_none());
        });
    }

    #[test]
    fn the_sound_test_has_no_video() {
        run(async {
            let backend = Arc::new(DemoBackend::default());
            let mut events = backend.clone().subscribe();
            let call = backend.place_sound_test_call().await.expect("places");
            next_call_event(&mut events).await;
            tokio::time::sleep(DEMO_VIDEO_EVERY * 2).await;
            assert!(backend.remote_video(&call).is_none());
        });
    }

    #[test]
    fn set_camera_turns_the_local_camera_on_and_off() {
        let backend = DemoBackend::default();
        let call = CallId("demo-call".into());
        assert!(backend.local_video(&call).is_none());
        block_on(backend.set_camera(&call, true)).expect("on");
        assert!(lock(&backend.cameras_on).contains(&call));
        let own = backend.local_video(&call).expect("a self-view");
        assert_eq!(own.bgra.len(), (own.width * own.height * 4) as usize);
        block_on(backend.set_camera(&call, false)).expect("off");
        assert!(!lock(&backend.cameras_on).contains(&call));
        assert!(backend.local_video(&call).is_none());
    }

    #[test]
    fn devices_are_listed_and_the_chosen_one_is_used() {
        let backend = DemoBackend::default();
        let devices = block_on(backend.list_devices()).expect("lists");
        assert_eq!(devices.cameras, DEMO_CAMERAS);
        assert_eq!(devices.speakers.len(), DEMO_SPEAKERS.len());
        assert_eq!(backend.device_in_use(DeviceKind::Camera), 0);
        block_on(backend.set_device(DeviceKind::Camera, Some("Desk Camera"))).expect("set");
        assert_eq!(backend.device_in_use(DeviceKind::Camera), 1);
        block_on(backend.set_device(DeviceKind::Camera, None)).expect("set");
        assert_eq!(backend.device_in_use(DeviceKind::Camera), 0);
    }

    #[test]
    fn a_chosen_device_that_is_missing_falls_back_to_the_default() {
        let backend = DemoBackend::default();
        block_on(backend.set_device(DeviceKind::Microphone, Some("Unplugged headset")))
            .expect("set");
        assert_eq!(backend.device_in_use(DeviceKind::Microphone), 0);
    }

    #[test]
    fn switching_cameras_changes_the_self_view() {
        let backend = DemoBackend::default();
        let call = CallId(DEMO_CALL_ID.into());
        block_on(backend.set_camera(&call, true)).expect("on");
        let first = backend.local_video(&call).expect("a self-view");
        block_on(backend.set_device(DeviceKind::Camera, Some("Desk Camera"))).expect("set");
        let second = backend.local_video(&call).expect("a self-view");
        assert_ne!(first.sequence, second.sequence);
        assert_ne!(first.bgra, second.bgra);
    }

    #[test]
    fn the_self_view_is_not_symmetric_so_mirroring_shows() {
        let own = demo_self_view(0);
        let w = own.width as usize;
        let pixel = |x: usize, y: usize| {
            let at = (y * w + x) * 4;
            own.bgra[at..at + 4].to_vec()
        };
        let y = own.height as usize / 4;
        assert_ne!(pixel(w / 8, y), pixel(w - 1 - w / 8, y));
    }

    #[test]
    fn channels_cannot_be_called() {
        let backend = DemoBackend::default();
        let channel = backend
            .state()
            .threads
            .iter()
            .find(|t| t.conversation.is_channel())
            .map(|t| t.conversation.id.clone())
            .expect("demo has a channel");
        assert!(block_on(backend.place_call(&channel)).is_err());
    }

    fn block_on<T>(future: BoxFuture<'_, T>) -> snak_chat::Result<T> {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(|e| ChatError::Other(e.to_string()))?
            .block_on(future)
    }

    #[test]
    fn people_search_matches_part_of_a_name_and_nothing_for_an_empty_query() {
        let backend = DemoBackend::default();
        let found = block_on(backend.search_people("lin")).expect("search");
        assert_eq!(
            found.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["sara"]
        );
        assert!(
            block_on(backend.search_people("  "))
                .expect("search")
                .is_empty()
        );
    }

    #[test]
    fn opening_a_dm_creates_it_once_and_reuses_it() {
        let backend = DemoBackend::default();
        let count = |b: &DemoBackend| block_on(b.conversations()).expect("list").len();
        let before = count(&backend);
        let id = block_on(backend.open_direct_chat("sara")).expect("open");
        assert_eq!(id, ConversationId("dm-sara".into()));
        assert_eq!(
            block_on(backend.open_direct_chat("sara")).expect("open"),
            id
        );
        assert_eq!(count(&backend), before + 1);
        assert!(block_on(backend.open_direct_chat("nobody")).is_err());
    }

    #[test]
    fn opening_a_conversation_marks_it_read() {
        let backend = DemoBackend::default();
        let id = ConversationId("eng-backend".into());
        let before = block_on(backend.conversations()).expect("list");
        assert!(before.iter().any(|c| c.id == id && c.unread));
        block_on(backend.messages(&id)).expect("messages");
        let after = block_on(backend.conversations()).expect("list");
        assert!(after.iter().any(|c| c.id == id && !c.unread));
    }

    #[test]
    fn unread_counts_grow_with_new_messages_and_clear_on_read() {
        let backend = DemoBackend::default();
        let id = ConversationId("eng-backend".into());
        assert_eq!(block_on(backend.unread_count(&id)).expect("count"), Some(3));
        let quiet = ConversationId("dm-maja".into());
        assert_eq!(block_on(backend.unread_count(&quiet)).expect("count"), None);
        block_on(backend.mark_read(&id)).expect("read");
        assert_eq!(block_on(backend.unread_count(&id)).expect("count"), None);
    }

    #[test]
    fn only_the_newest_page_is_loaded() {
        let backend = DemoBackend::default();
        let id = ConversationId("eng-general".into());
        let page = block_on(backend.messages(&id)).expect("messages");
        assert_eq!(page.messages.len(), PAGE);
        assert!(page.older.is_some());
    }

    #[test]
    fn older_pages_run_out() {
        let backend = DemoBackend::default();
        let id = ConversationId("eng-general".into());
        let first = block_on(backend.messages(&id)).expect("messages");
        assert_eq!(first.messages.len(), PAGE);
        let mut seen: Vec<String> = first.messages.iter().map(|m| m.id.0.clone()).collect();
        let mut cursor = first.older;
        while let Some(older) = cursor.take() {
            let page = block_on(backend.older_messages(&id, &older)).expect("older");
            assert!(!page.messages.is_empty());
            seen.extend(page.messages.iter().map(|m| m.id.0.clone()));
            cursor = page.older;
        }
        // Every id shows exactly once, and the backlog runs deeper than a
        // single page.
        assert!(seen.len() > PAGE);
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), seen.len());
    }

    #[test]
    fn replies_land_under_their_post() {
        let backend = DemoBackend::default();
        let id = ConversationId("eng-backend".into());
        let posts = block_on(backend.messages(&id)).expect("messages");
        let count = posts.messages.len();
        let root = posts.messages[0].id.clone();
        block_on(backend.send(&id, Some(&root), "on it")).expect("send");
        let posts = block_on(backend.messages(&id)).expect("messages");
        assert_eq!(posts.messages.len(), count);
        assert!(
            matches!(&posts.messages[0].replies.last().expect("reply").body, Body::Html(h) if h == "<p>on it</p>")
        );
    }

    #[test]
    fn sent_text_is_escaped() {
        let backend = DemoBackend::default();
        let id = ConversationId("dm-jonas".into());
        block_on(backend.send(&id, None, "<b>hi</b>")).expect("send");
        let messages = block_on(backend.messages(&id)).expect("messages");
        assert!(
            matches!(&messages.messages.last().expect("message").body, Body::Html(h) if h == "<p>&lt;b&gt;hi&lt;/b&gt;</p>")
        );
    }

    #[test]
    fn upcoming_meetings_skip_ended_ones_and_keep_https_links() {
        let backend = DemoBackend::new();
        let meetings = run(backend.upcoming_meetings()).expect("meetings");
        let now = Utc::now();
        assert!(meetings.len() >= 3);
        assert!(meetings.iter().all(|m| !m.has_ended(now)));
        assert!(
            meetings
                .windows(2)
                .all(|w| w[0].starts_at <= w[1].starts_at)
        );
        assert!(meetings.iter().any(|m| m.safe_join_url().is_some()));
        assert!(meetings.iter().any(|m| m.join_url.is_none()));
    }

    #[test]
    fn members_are_the_people_who_wrote_in_the_conversation() {
        let backend = DemoBackend::default();
        let dm = block_on(backend.members(&ConversationId("dm-jonas".into()))).expect("members");
        assert_eq!(
            dm.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["jonas"]
        );
        let channel =
            block_on(backend.members(&ConversationId("eng-backend".into()))).expect("members");
        assert!(channel.len() > 1);
        assert!(channel.iter().all(|p| p.id != ME_ID));
    }

    #[test]
    fn sent_html_is_kept_as_formatted() {
        let backend = DemoBackend::default();
        let id = ConversationId("dm-jonas".into());
        block_on(backend.send_html(&id, None, "<p><b>hi</b></p>", "**hi**", &[])).expect("send");
        let messages = block_on(backend.messages(&id)).expect("messages");
        assert!(
            matches!(&messages.messages.last().expect("message").body, Body::Html(h) if h == "<p><b>hi</b></p>")
        );
    }

    #[test]
    fn previews_keep_list_items_apart() {
        assert_eq!(
            preview(
                "maja",
                "<ul><li>Scope agreed</li><li>Estimate due Friday</li></ul>"
            ),
            "Maja Holm: Scope agreed Estimate due Friday"
        );
    }

    #[test]
    fn activity_plays_once() {
        let backend = DemoBackend::default();
        let landed = std::iter::from_fn(|| backend.simulate_activity())
            .take(10)
            .count();
        assert_eq!(landed, 4);
    }

    #[test]
    fn activity_marks_target_unread() {
        let backend = DemoBackend::default();
        let changed = backend.simulate_activity().expect("lands");
        let list = block_on(backend.conversations()).expect("list");
        assert!(list.iter().any(|c| c.id == changed && c.unread));
    }
}
