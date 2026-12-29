use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::base::Selectable as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, TitleBar, WindowExt as _,
    avatar::Avatar,
    button::{Button, ButtonVariants as _},
    command::CommandState,
    date_picker::{DatePicker, DatePickerEvent, DatePickerState},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    highlighter::HighlightTheme,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    message_scroller::{MessageScroller, MessageScrollerState},
    popover::Popover,
    scroll::ScrollableElement as _,
    status_bar::StatusBar,
    text::{TextView, TextViewStyle},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use snak_composer::{Composer, ComposerEvent, Draft};

use crate::code_blocks;
use crate::composer_emoji::ComposerEmoji;
use crate::composer_mentions::ComposerMentions;
use crate::emoji_picker::{EmojiPicker, PickerEvent};
use snak_chat::{
    Body, CallDevices, CallId, ChatBackend, ChatError, Connector, Conversation, ConversationId,
    ConversationKind, DeviceKind, Event, Group, ImageRef, IncomingMessage, LoginPrompt, Meeting,
    Message, MessageId, MessagesPage, Profile, QuickReaction, UNREAD_COUNT_LIMIT, VideoFrame,
};

use crate::call_devices::{self, DeviceOption};

use crate::prefs::{Placement, Prefs, group_key, team_key};
use crate::settings::{Appearance, Settings};
use crate::settings_window::SettingsWindow;
use crate::sidebar;
use crate::timeline::{self, Timeline};
use crate::*;

#[cfg(feature = "devtools")]
mod devtools;

// Push is the main update path; polling is the fallback when push is down
// or a backend doesn't have it.
/// How long a typing indicator lives without a fresh "typing" from Teams,
/// which repeats it every few seconds while someone types (Squads uses 4).
const TYPING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
/// A stop push can be lost to a reconnect, so a ring also ends on its own.
const RING_TIMEOUT: Duration = Duration::from_secs(60);
const CALL_TAG: &str = "call:";
/// `trouter.message_loss` comes in bursts (5 within 20 s after a connect);
/// one refetch covers all that arrive within this window.
const RESYNC_DELAY: Duration = Duration::from_secs(3);
const ANSWER_ACTION: &str = "answer";
const DISMISS_ACTION: &str = "dismiss";
/// Teams can redeliver an invite after its ring ended; these never ring again.
const ENDED_CALLS_KEPT: usize = 16;
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const MEETINGS_REFRESH: Duration = Duration::from_secs(5 * 60);
const MEETINGS_STALE_ON_FOCUS: Duration = Duration::from_secs(60);
const MEETINGS_HUNG_AFTER: Duration = Duration::from_secs(2 * 60);
const UPCOMING_SHOWN: usize = 4;
const UPCOMING_KEY: &str = "upcoming";
/// Repaints land just after a meeting boundary, never a frame before it.
const MEETING_CHANGE_SLACK: Duration = Duration::from_millis(500);
const DEFAULT_SIDEBAR_WIDTH: f32 = 272.;
const MIN_SIDEBAR_WIDTH: f32 = 180.;
const MAX_SIDEBAR_WIDTH: f32 = 480.;
const DEFAULT_THREAD_WIDTH: f32 = 400.;
const MIN_THREAD_WIDTH: f32 = 280.;
const MAX_THREAD_WIDTH: f32 = 600.;
const SNAK_OPEN: &str = "SNAK_OPEN";
/// Unsent text for the `SNAK_OPEN` conversation in the demo, so a screenshot
/// can show what typing it brings up (`:thu` and its suggestions).
const SNAK_DEMO_DRAFT: &str = "SNAK_DEMO_DRAFT";
/// Starts the demo with the composer's emoji picker open, for screenshots.
const SNAK_DEMO_EMOJI_PICKER: &str = "SNAK_DEMO_EMOJI_PICKER";
/// Starts the demo with the bug report dialog open, for screenshots.
const SNAK_DEMO_REPORT: &str = "SNAK_DEMO_REPORT";
const OPEN_TIMELINE: &str = "timeline";
const TIMELINE_CONVERSATIONS: usize = 20;
const TIMELINE_FETCHES_AT_ONCE: usize = 4;
/// Older pages load once the top visible row is this close to the end.
const TIMELINE_ROWS_BEFORE_END: usize = 40;
const UNREAD_COUNTS_AT_ONCE: usize = 4;

/// A count is fetched again only once the conversation's last activity moves.
struct UnreadCount {
    activity: Option<chrono::DateTime<chrono::Utc>>,
    count: Option<u32>,
}

enum SidebarRow {
    Header(Header),
    Item {
        conversation: Conversation,
        depth: usize,
        /// Show the team name next to a channel shown outside its team.
        show_group: bool,
    },
}

#[derive(Clone)]
struct Header {
    /// Collapse key in prefs.
    key: String,
    label: String,
    depth: usize,
    collapsed: bool,
    /// Set for team headers, which can be filed into sections.
    team: Option<String>,
    section: Option<usize>,
}

impl Header {
    fn new(key: &str, label: &str, depth: usize) -> Self {
        Self {
            key: key.to_string(),
            label: label.to_string(),
            depth,
            collapsed: false,
            team: None,
            section: None,
        }
    }
}

#[derive(Clone)]
enum ImageState {
    Loading,
    Ready(LoadedImage),
    Failed(std::time::Instant),
}

#[derive(Clone)]
struct LoadedImage {
    data: Arc<Image>,
    /// Real pixel size, read from the header.
    size: Option<(u32, u32)>,
    /// First frame of an animated GIF, shown while it isn't playing;
    /// GPUI's img has no pause, so a still is the way to stop it.
    still: Option<Arc<Image>>,
}

fn first_frame_png(bytes: &[u8]) -> Option<Arc<Image>> {
    use image::AnimationDecoder as _;
    let decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes)).ok()?;
    let mut frames = decoder.into_frames();
    let first = frames.next()?.ok()?;
    // A single-frame GIF is just a picture; nothing to pause.
    frames.next()?.ok()?;
    let mut png = Vec::new();
    first
        .into_buffer()
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(Arc::new(Image::from_bytes(ImageFormat::Png, png)))
}

/// GIFs the user clicked; they play when this differs from the autoplay setting.
type GifToggles = Rc<RefCell<std::collections::HashSet<String>>>;

/// The loaded page's top row was on screen, so the reader has scrolled as
/// high as what's loaded goes: the page before it belongs on screen.
type TopSeen = Rc<Cell<bool>>;

/// Shared with the timeline renderers, which run outside this view's update.
type ImageCache = Rc<RefCell<HashMap<String, ImageState>>>;

/// Opens the thread panel for a channel post.
type OnThread = Rc<dyn Fn(MessageId, &mut Window, &mut App)>;
type OnEdit = Rc<dyn Fn(MessageId, String, &mut Window, &mut App)>;
type OnDelete = Rc<dyn Fn(MessageId, &mut Window, &mut App)>;
/// Toggles the user's reaction: message, reaction key, its emoji, and on/off.
type OnReact = Rc<dyn Fn(MessageId, String, String, bool, &mut Window, &mut App)>;

/// Asked of the backend to learn whether it takes reactions beyond the quick row.
const PROBE_EMOJI: (&str, &str) = ("🙂", "slightly smiling face");

/// Opens the emoji picker for a message's reactions, or closes it with `None`.
type OnPickReaction = Rc<dyn Fn(Option<MessageId>, &mut Window, &mut App)>;

#[derive(Clone)]
struct Reacting {
    quick: &'static [QuickReaction],
    on_react: OnReact,
    /// Set when the backend takes any emoji, so the picker sits by the quick row.
    picker: Option<Entity<EmojiPicker>>,
    picking: Option<MessageId>,
    on_pick: OnPickReaction,
}
type OpenProfile = Arc<dyn Fn(String, &mut Window, &mut App) + Send + Sync>;
/// Opens the image viewer over a message's images, starting at `index`.
type OpenImageViewer = Arc<dyn Fn(Vec<ImageRef>, usize, &mut Window, &mut App) + Send + Sync>;

#[derive(Clone, Copy)]
enum ResizeEdge {
    Sidebar,
    Thread,
}

struct Resizing {
    edge: ResizeEdge,
    start_x: f32,
    start_width: f32,
}

/// A thread the user participated in, cached for the threads view.
#[derive(Clone)]
struct ThreadEntry {
    conversation: ConversationId,
    root_id: MessageId,
    channel_title: String,
    team_name: Option<String>,
    author: String,
    preview: String,
    reply_count: usize,
    last_activity: Option<chrono::DateTime<chrono::Utc>>,
}

enum Screen {
    Starting,
    Login { prompt: Option<LoginPrompt> },
    Main,
}

struct Ringing {
    call: CallId,
    caller: String,
    group: bool,
}

impl Ringing {
    fn tag(&self) -> SharedString {
        format!("{CALL_TAG}{}", self.call.0).into()
    }

    fn title(&self) -> String {
        match (self.caller.is_empty(), self.group) {
            (true, false) => "Incoming call".into(),
            (true, true) => "Incoming group call".into(),
            (false, false) => format!("{} is calling", self.caller),
            (false, true) => format!("{} is calling you into a group call", self.caller),
        }
    }
}

/// Where an outgoing call goes.
enum Outgoing {
    Conversation(ConversationId),
    SoundTest,
}

/// A call running inside Snak, from answering or placing it until it ends.
struct ActiveCall {
    /// `None` while a placed call waits for the service to name it.
    call: Option<CallId>,
    with: String,
    connected_at: Option<std::time::Instant>,
    muted: bool,
    camera_on: bool,
    /// The far end's newest picture, and the frame number it came from.
    video: Option<(u64, Arc<RenderImage>)>,
    /// What the user's own camera sends, the same way.
    self_view: Option<(u64, Arc<RenderImage>)>,
    _tick: Option<Task<()>>,
    _video_tick: Option<Task<()>>,
    _devices_tick: Option<Task<()>>,
}

/// About 15 frames a second: smooth enough for a face, light on redraws.
const VIDEO_POLL: Duration = Duration::from_millis(66);
const CALL_VIDEO_HEIGHT: f32 = 240.;
const SELF_VIEW_HEIGHT: f32 = 72.;
/// How often a call looks for plugged-in and unplugged devices.
const DEVICES_POLL: Duration = Duration::from_secs(5);
/// How long one device switch may take before the queue gives up on it
/// and moves on. Past the 60 s a camera waits for the system's permission
/// prompt.
const DEVICE_SWITCH_TIMEOUT: Duration = Duration::from_secs(75);

/// Which way a picture is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Facing {
    /// As the camera sent it: the far end.
    AsSent,
    /// Flipped left to right, like a mirror: the user's own self-view.
    /// Only the preview flips; the far end gets the camera as it is.
    Mirrored,
}

/// A GPUI image of a BGRA frame; `None` when the buffer doesn't match its size.
fn video_image(frame: &VideoFrame, facing: Facing) -> Option<Arc<RenderImage>> {
    let mut buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra.to_vec())?;
    if facing == Facing::Mirrored {
        image::imageops::flip_horizontal_in_place(&mut buffer);
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Puts `frame` in `slot` when it is new and frees the picture it
/// replaces; `true` when the slot changed.
fn swap_frame(
    slot: &mut Option<(u64, Arc<RenderImage>)>,
    frame: Option<VideoFrame>,
    facing: Facing,
    cx: &mut Context<Snak>,
) -> bool {
    let shown = slot.as_ref().map(|(sequence, _)| *sequence);
    let replaced = match frame {
        Some(frame) if Some(frame.sequence) != shown => {
            let Some(image) = video_image(&frame, facing) else {
                return false;
            };
            slot.replace((frame.sequence, image))
        }
        Some(_) => return false,
        None => match slot.take() {
            Some(old) => Some(old),
            None => return false,
        },
    };
    if let Some((_, old)) = replaced {
        cx.drop_image(old, None);
    }
    true
}

impl ActiveCall {
    fn new(call: Option<CallId>, with: String) -> Self {
        Self {
            call,
            with,
            connected_at: None,
            muted: false,
            camera_on: false,
            video: None,
            self_view: None,
            _tick: None,
            _video_tick: None,
            _devices_tick: None,
        }
    }

    fn is(&self, call: &CallId) -> bool {
        self.call.as_ref() == Some(call)
    }

    fn status(&self) -> String {
        match self.connected_at {
            Some(at) => call_duration(at.elapsed()),
            None => "Connecting…".into(),
        }
    }
}

fn call_duration(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub struct Snak {
    focus: FocusHandle,
    connector: Arc<dyn Connector>,
    backend: Option<Arc<dyn ChatBackend>>,
    screen: Screen,
    error: Option<SharedString>,
    live: bool,
    ringing: Option<Ringing>,
    resync_pending: bool,
    ended_calls: VecDeque<CallId>,
    active_call: Option<ActiveCall>,
    /// The microphones, speakers and cameras the backend last listed, for
    /// the device menu. Names are shown, never logged.
    devices: CallDevices,
    devices_task: Option<Task<()>>,
    devices_listing: bool,
    /// The choices the backend last took without an error, to go back to
    /// when a switch fails.
    devices_working: crate::prefs::CallDeviceChoice,
    /// Grows when the device list or the choice changes, so the settings
    /// window redraws only then.
    devices_revision: u64,
    /// Kinds whose choice the backend hasn't been told yet. One worker
    /// tells it in order, reading the choice as it goes, so the newest
    /// choice is always the last one sent.
    devices_unsent: Vec<DeviceKind>,
    devices_sending: bool,
    /// Kinds whose last switch failed, so picking the same device again
    /// tries again.
    devices_failed: HashSet<DeviceKind>,
    /// The open command palette's lists, to swap in fresh device rows.
    pub(crate) palette_lists: std::rc::Weak<RefCell<crate::palette::PaletteLists>>,
    /// Bumped whenever a session ends. Detached requests (send, mark read)
    /// outlive `end_session`, so they check it before reporting back: an old
    /// session's "expired" must not sign the next one out.
    session: u64,
    /// The `session` value of the last sign-out, which throws drafts away;
    /// an expiry keeps them.
    drafts_cleared: u64,

    conversations: Vec<Conversation>,
    jump: Entity<InputState>,
    pub(crate) palette: Entity<CommandState>,
    prefs: Prefs,
    show_hidden: bool,
    section_name: Entity<InputState>,

    selected: Option<ConversationId>,
    showing_unreads: bool,
    showing_threads: bool,
    showing_timeline: bool,
    /// Threads the user posted in or started, collected as channels load.
    my_threads: Vec<ThreadEntry>,
    /// Cross-conversation timeline, loaded on demand.
    timeline: Timeline,
    timeline_rows: Rc<Vec<timeline::Row>>,
    timeline_list: ListState,
    timeline_drawn_top: Rc<Cell<usize>>,
    timeline_checked_top: Rc<Cell<usize>>,
    timeline_loading: bool,
    timeline_task: Option<Task<()>>,
    timeline_older_task: Option<Task<()>>,
    timeline_date: Entity<DatePickerState>,
    timeline_jump: Option<chrono::NaiveDate>,
    unread_counts: HashMap<ConversationId, UnreadCount>,
    unread_count_task: Option<Task<()>>,
    unread_counting: bool,
    unread_counts_dirty: bool,
    /// A conversation to open once the list has loaded (`SNAK_OPEN`), so
    /// `scripts/screenshot.sh` can start on a channel without clicking.
    open_on_load: Option<ConversationId>,
    /// Opens the bug report once the list has loaded (`SNAK_DEMO_REPORT`).
    report_on_load: bool,
    rows: Rc<Vec<Message>>,
    scroller: Entity<MessageScrollerState>,
    composer: Entity<Composer>,
    composer_mentions: Entity<ComposerMentions>,
    thread_composer_mentions: Entity<ComposerMentions>,
    reaction_picker: Entity<EmojiPicker>,
    /// The message whose reaction picker is open.
    reaction_target: Option<MessageId>,

    images: ImageCache,
    gif_toggles: GifToggles,
    pending: Vec<Pending>,
    next_pending: u64,
    refetch_task: Option<Task<()>>,
    refetch_started: Option<(Option<ConversationId>, std::time::Instant)>,
    login_in_flight: bool,
    reset_composer: bool,
    reset_thread_composer: bool,
    refocus_main: bool,
    /// Unsent thread replies, per conversation and thread root.
    thread_drafts: HashMap<(ConversationId, MessageId), Draft>,
    sidebar_loading: bool,
    sidebar_dirty: bool,
    /// Unsent composer text per conversation.
    drafts: HashMap<ConversationId, Draft>,
    /// Presence by person, from push; the service's own word for it.
    presences: HashMap<String, PresenceInfo>,
    /// DM partners' photos, keyed by display name, shown in the sidebar
    /// and the profile panel.
    avatars: HashMap<String, Arc<Image>>,
    /// Names whose photo is on its way.
    avatar_pending: HashSet<String>,
    /// Who is typing where, and until when: a "stopped" doesn't always arrive.
    typing: HashMap<ConversationId, (String, std::time::Instant)>,
    thread_root: Option<MessageId>,
    thread_rows: Rc<Vec<Message>>,
    thread_scroller: Entity<MessageScrollerState>,
    thread_composer: Entity<Composer>,

    /// The image viewer, when one is open.
    image_viewer: Option<ImageViewer>,
    /// The profile panel's person, when one is open.
    profile: Option<Profile>,
    /// Their DM's messages, listed under the profile.
    profile_rows: Rc<Vec<Message>>,
    /// The fetch for the panel; replacing or dropping it cancels a stale one,
    /// so a slow answer can't reopen a closed panel or override a newer click.
    profile_task: Option<Task<()>>,
    /// Refetches the open profile's DM when a message lands there. Kept apart
    /// from `profile_task` so it never cancels a click on someone else.
    profile_refetch_task: Option<Task<()>>,
    /// Counts opens and closes; a fetch only lands if none happened since it
    /// started, so a refetch for the old person can't override a newer click.
    profile_opened: u64,
    /// The `profile_opened` the shown profile was fetched under. A DM refetch
    /// carries this, not the latest count, so it loses to a pending click.
    profile_shown: u64,
    profile_scroller: Entity<MessageScrollerState>,

    /// Message search state.
    search_input: Entity<InputState>,
    search_results: Vec<snak_chat::SearchResult>,
    search_task: Option<Task<()>>,
    searching: bool,

    /// Panel being dragged: which edge and the mouse X when it started.
    resizing: Option<Resizing>,

    auth_task: Option<Task<()>>,
    sidebar_task: Option<Task<()>>,
    /// Upcoming meetings, soonest first, refreshed every [`MEETINGS_REFRESH`].
    meetings: Rc<Vec<Meeting>>,
    meetings_task: Option<Task<()>>,
    /// Wakes at the next meeting start or end so "Now" and "Ended" flip on time.
    meeting_repaint_task: Option<Task<()>>,
    /// When the last calendar fetch started, whatever came of it.
    meetings_attempted_at: Option<std::time::Instant>,
    meetings_in_flight: bool,
    conversation_task: Option<Task<()>>,
    /// Where the page before the loaded rows keeps going, from the last page
    /// the service served; `None` once it ran out of earlier messages.
    older: Option<String>,
    /// The page before the loaded rows loads one at a time; the task is set
    /// while it does, so scrolling doesn't stack fetches.
    older_task: Option<Task<()>>,
    top_seen: TopSeen,
    poll_task: Option<Task<()>>,
    events_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Snak {
    pub fn new(connector: Arc<dyn Connector>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let jump = cx.new(|cx| InputState::new(window, cx).placeholder("Jump to…  ⌘K"));
        let composer = cx.new(|cx| Composer::new("Message", window, cx));
        let thread_composer = cx.new(|cx| Composer::new("Reply", window, cx));
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search messages…"));
        let composer_emoji = cx.new(|cx| ComposerEmoji::new(composer.clone(), window, cx));
        let thread_composer_emoji =
            cx.new(|cx| ComposerEmoji::new(thread_composer.clone(), window, cx));
        let composer_mentions = cx.new(|cx| {
            ComposerMentions::new(composer.clone(), composer_emoji.clone().into(), None, cx)
        });
        let thread_composer_mentions = cx.new(|cx| {
            ComposerMentions::new(
                thread_composer.clone(),
                thread_composer_emoji.into(),
                Some(composer_mentions.clone()),
                cx,
            )
        });
        let reaction_picker = cx.new(|cx| EmojiPicker::new(window, cx));
        let demo = std::env::args().any(|arg| arg == "--demo");
        if demo && std::env::var_os(SNAK_DEMO_EMOJI_PICKER).is_some() {
            composer_emoji.update(cx, |this, _| this.open_picker());
        }
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let thread_scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let profile_scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let timeline_list = ListState::new(0, ListAlignment::Top, px(400.));
        let view = cx.weak_entity();
        timeline_list.set_scroll_handler(move |_, _, cx| {
            let view = view.clone();
            cx.defer(move |cx| {
                view.update(cx, |this, cx| this.check_timeline_older(cx))
                    .ok();
            });
        });
        let timeline_date = cx.new(|cx| DatePickerState::new(window, cx));

        let subscriptions = vec![
            cx.subscribe(&timeline_date, |this, _, event: &DatePickerEvent, cx| {
                let DatePickerEvent::Change(value) = event;
                match value.start() {
                    Some(start) => this.jump_timeline_to(start.date(), cx),
                    None => this.timeline_jump = None,
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.apply_appearance(window, cx)
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.meetings_on_focus(cx);
                }
            }),
            cx.observe(&scroller, |this, _, cx| {
                this.check_older(cx);
                cx.notify();
            }),
            cx.observe(&thread_scroller, |_, _, cx| cx.notify()),
            cx.observe(&profile_scroller, |_, _, cx| cx.notify()),
            cx.subscribe_in(&jump, window, |this, _, event, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.open_first_match(window, cx),
                _ => {}
            }),
            cx.subscribe_in(
                &search_input,
                window,
                |this, _, event, window, cx| match event {
                    InputEvent::Change => this.run_search(cx),
                    InputEvent::PressEnter { .. } => this.open_first_search_result(window, cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
                if *event == ComposerEvent::Submit {
                    this.send(false, window, cx);
                }
            }),
            cx.subscribe_in(&thread_composer, window, |this, _, event, window, cx| {
                if *event == ComposerEvent::Submit {
                    this.send(true, window, cx);
                }
            }),
            cx.subscribe(&reaction_picker, |this, _, event: &PickerEvent, cx| {
                let Some(id) = this.reaction_target.take() else {
                    return;
                };
                if let PickerEvent::Picked(emoji) = event
                    && let Some(key) = this.chip_key(&id, &emoji.glyph).or_else(|| {
                        this.backend
                            .as_ref()
                            .and_then(|b| b.emoji_reaction_key(&emoji.glyph, emoji.label()))
                    })
                {
                    this.set_reaction(id, key, emoji.glyph.clone(), true, cx);
                }
                cx.notify();
            }),
        ];

        let connector_name = connector.service_name().to_string();
        let connector_name = connector_name.as_str();
        let mut this = Self {
            focus: cx.focus_handle(),
            connector,
            backend: None,
            screen: Screen::Starting,
            error: None,
            live: false,
            ringing: None,
            resync_pending: false,
            ended_calls: VecDeque::new(),
            active_call: None,
            devices: CallDevices::default(),
            devices_task: None,
            devices_listing: false,
            devices_working: Default::default(),
            devices_revision: 0,
            devices_unsent: Vec::new(),
            devices_sending: false,
            devices_failed: HashSet::new(),
            palette_lists: std::rc::Weak::new(),
            session: 0,
            drafts_cleared: 0,
            conversations: Vec::new(),
            jump,
            palette: cx.new(|cx| CommandState::new(window, cx)),
            prefs: Prefs::load(connector_name),
            show_hidden: false,
            section_name: cx.new(|cx| InputState::new(window, cx).placeholder("Section name")),
            selected: None,
            showing_unreads: true,
            showing_threads: false,
            showing_timeline: false,
            my_threads: Vec::new(),
            timeline: Timeline::default(),
            timeline_rows: Rc::default(),
            timeline_list,
            timeline_drawn_top: Rc::default(),
            timeline_checked_top: Rc::default(),
            timeline_loading: false,
            timeline_task: None,
            timeline_older_task: None,
            timeline_date,
            timeline_jump: None,
            unread_counts: HashMap::new(),
            unread_count_task: None,
            unread_counting: false,
            unread_counts_dirty: false,
            open_on_load: std::env::var(SNAK_OPEN).ok().map(ConversationId),
            report_on_load: demo && std::env::var_os(SNAK_DEMO_REPORT).is_some(),
            rows: Rc::default(),
            scroller,
            composer,
            composer_mentions,
            thread_composer_mentions,
            reaction_picker,
            reaction_target: None,
            images: ImageCache::default(),
            gif_toggles: GifToggles::default(),
            pending: Vec::new(),
            next_pending: 0,
            refetch_task: None,
            refetch_started: None,
            login_in_flight: false,
            reset_composer: false,
            reset_thread_composer: false,
            refocus_main: false,
            thread_drafts: HashMap::new(),
            sidebar_loading: false,
            sidebar_dirty: false,
            drafts: std::env::var(SNAK_OPEN)
                .ok()
                .zip(std::env::var(SNAK_DEMO_DRAFT).ok().filter(|_| demo))
                .map(|(id, draft)| (ConversationId(id), Draft::new(draft.replace("\\n", "\n"))))
                .into_iter()
                .collect(),
            presences: HashMap::new(),
            image_viewer: None,
            avatars: HashMap::new(),
            avatar_pending: HashSet::new(),
            typing: HashMap::new(),
            thread_root: None,
            thread_rows: Rc::default(),
            thread_scroller,
            thread_composer,
            profile: None,
            profile_rows: Rc::default(),
            profile_task: None,
            profile_refetch_task: None,
            profile_opened: 0,
            profile_shown: 0,
            profile_scroller,
            search_input,
            search_results: Vec::new(),
            search_task: None,
            searching: false,
            resizing: None,
            auth_task: None,
            sidebar_task: None,
            meetings: Rc::default(),
            meetings_task: None,
            meeting_repaint_task: None,
            meetings_attempted_at: None,
            meetings_in_flight: false,
            conversation_task: None,
            older: None,
            older_task: None,
            top_seen: TopSeen::default(),
            poll_task: None,
            events_task: None,
            _subscriptions: subscriptions,
        };
        window.focus(&this.focus, cx);
        Self::setup_notifications(cx.entity().downgrade(), cx);
        this.restore(cx);
        this
    }

    // Sign-in

    fn restore(&mut self, cx: &mut Context<Self>) {
        self.screen = Screen::Starting;
        // This replaces any sign-in task, which then never clears the flag itself.
        self.login_in_flight = false;
        let connector = self.connector.clone();
        // Storage first, so the saved login is read from wherever the user keeps it.
        let storage = Settings::get(cx).credential_storage();
        self.auth_task = Some(cx.spawn(async move |this, cx| {
            let result = io(async move {
                connector.set_credential_storage(storage).await?;
                connector.restore().await
            })
            .await;
            this.update(cx, |this, cx| match result {
                Ok(Some(backend)) => this.signed_in(backend, cx),
                Ok(None) => this.begin_login(cx),
                Err(e) => this.show_error(e, cx),
            })
            .ok();
        }));
        cx.notify();
    }

    fn begin_login(&mut self, cx: &mut Context<Self>) {
        self.screen = Screen::Login { prompt: None };
        self.login_in_flight = true;
        let connector = self.connector.clone();
        self.auth_task = Some(cx.spawn(async move |this, cx| {
            let prompt = match io({
                let connector = connector.clone();
                async move { connector.start_login().await }
            })
            .await
            {
                Ok(prompt) => prompt,
                Err(e) => {
                    this.update(cx, |this, cx| {
                        this.login_in_flight = false;
                        this.show_error(e, cx)
                    })
                    .ok();
                    return;
                }
            };
            this.update(cx, |this, cx| {
                this.screen = Screen::Login {
                    prompt: Some(prompt.clone()),
                };
                cx.notify();
            })
            .ok();

            let result = io(async move { connector.finish_login(&prompt).await }).await;
            this.update(cx, |this, cx| {
                this.login_in_flight = false;
                match result {
                    Ok(backend) => this.signed_in(backend, cx),
                    Err(e) => this.show_error(e, cx),
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn signed_in(&mut self, backend: Arc<dyn ChatBackend>, cx: &mut Context<Self>) {
        self.backend = Some(backend.clone());
        self.screen = Screen::Main;
        self.error = None;
        self.load_conversations(cx);
        self.watch_meetings(cx);
        self.listen(backend.clone(), cx);
        self.start_polling(cx);
        if self.calls_in_app() {
            self.devices_working = self.prefs.call_devices.clone();
            self.apply_device_choices(cx);
            self.refresh_devices(cx);
            if let Some((call, with)) = backend.connected_call() {
                self.adopt_call(call, with, cx);
            }
        }
        cx.spawn(async move |_, cx| {
            cx.background_executor()
                .spawn(async { crate::image_cache::evict() })
                .await;
        })
        .detach();
    }

    fn show_error(&mut self, error: ChatError, cx: &mut Context<Self>) {
        tracing::error!(error = %error, "shown to user");
        if matches!(error, ChatError::SessionExpired(_)) {
            self.session_expired(cx);
            return;
        }
        self.error = Some(error.to_string().into());
        if self.backend.is_none() && !matches!(self.screen, Screen::Login { .. }) {
            self.screen = Screen::Login { prompt: None };
        }
        cx.notify();
    }

    fn session_expired(&mut self, cx: &mut Context<Self>) {
        // Several in-flight requests can each report the expiry; the first
        // one starts the sign-in, and later ones must not replace its code.
        // A stale saved login at startup lands here too, with no backend yet.
        if self.login_in_flight {
            return;
        }
        tracing::warn!("session expired; asking to sign in again");
        // Expiry isn't the user's choice, so unsent text survives it.
        self.end_session(false, cx);
        self.error = Some("Your session expired. Sign in again.".into());
        self.begin_login(cx);
    }

    /// Drops everything tied to the signed-in account, including requests in
    /// flight, so nothing from it lands after the next sign-in.
    fn end_session(&mut self, clear_drafts: bool, cx: &mut Context<Self>) {
        self.session += 1;
        if clear_drafts {
            self.drafts_cleared = self.session;
            self.drafts.clear();
            self.thread_drafts.clear();
        } else {
            self.stash_drafts(cx);
        }
        // Composers need a window to change, so they're emptied on the next render.
        self.reset_composer = true;
        self.reset_thread_composer = true;
        // Returns at once; any slow cleanup (1Password, Touch ID) happens in
        // the background, and the sign-out already counts from here.
        self.connector.sign_out();
        self.stop_ringing(cx);
        self.clear_call(cx);
        self.devices = CallDevices::default();
        self.devices_task = None;
        self.devices_unsent.clear();
        self.devices_sending = false;
        self.devices_failed.clear();
        self.devices_listing = false;
        self.devices_revision += 1;
        self.backend = None;
        self.events_task = None;
        self.poll_task = None;
        self.sidebar_task = None;
        self.meetings_task = None;
        self.meeting_repaint_task = None;
        self.meetings_attempted_at = None;
        self.meetings_in_flight = false;
        self.meetings = Rc::default();
        self.conversation_task = None;
        self.older = None;
        self.older_task = None;
        self.refetch_task = None;
        self.sidebar_loading = false;
        self.sidebar_dirty = false;
        self.live = false;
        self.conversations.clear();
        self.selected = None;
        self.showing_unreads = true;
        self.showing_threads = false;
        self.showing_timeline = false;
        self.my_threads.clear();
        self.timeline.clear();
        self.timeline_rows = Rc::default();
        self.timeline_list.reset(0);
        self.timeline_loading = false;
        self.timeline_task = None;
        self.timeline_older_task = None;
        self.timeline_jump = None;
        self.unread_counts.clear();
        self.unread_count_task = None;
        self.unread_counting = false;
        self.unread_counts_dirty = false;
        self.thread_root = None;
        self.image_viewer = None;
        self.profile = None;
        self.profile_rows = Rc::default();
        self.profile_task = None;
        self.profile_refetch_task = None;
        self.profile_opened += 1;
        self.presences.clear();
        self.typing.clear();
        self.pending.clear();
        self.error = None;
        self.set_rows(Vec::new(), cx);
    }

    /// Keeps what's typed in both composers as drafts of where it was typed.
    /// Puts text that didn't send back into its conversation's (or thread's)
    /// draft, ahead of anything typed there since.
    fn keep_unsent(
        &mut self,
        to: &ConversationId,
        in_thread: bool,
        root: Option<MessageId>,
        draft: &Draft,
    ) {
        if in_thread {
            if let Some(root) = root {
                let key = (to.clone(), root);
                let existing = self.thread_drafts.remove(&key).unwrap_or_default();
                self.thread_drafts
                    .insert(key, join_drafts(draft, &existing));
            }
        } else {
            let existing = self.drafts.remove(to).unwrap_or_default();
            self.drafts
                .insert(to.clone(), join_drafts(draft, &existing));
        }
    }

    fn stash_drafts(&mut self, cx: &mut Context<Self>) {
        if let Some(conversation) = self.selected.clone() {
            let typed = self.composer.read(cx).draft(cx);
            put_draft(&mut self.drafts, conversation.clone(), typed);
            if let Some(root) = self.thread_root.clone() {
                let typed = self.thread_composer.read(cx).draft(cx);
                put_draft(&mut self.thread_drafts, (conversation, root), typed);
            }
        }
    }

    /// Saves the thread composer as the open thread's draft and empties it.
    fn put_away_thread_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(conversation), Some(root)) = (self.selected.clone(), self.thread_root.clone())
        {
            let typed = self.thread_composer.read(cx).draft(cx);
            put_draft(&mut self.thread_drafts, (conversation, root), typed);
        }
        self.thread_composer
            .update(cx, |composer, cx| composer.set_markdown("", window, cx));
    }

    fn new_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        crate::new_message::NewMessageDialog::open(backend, cx.weak_entity(), window, cx);
    }

    /// Opens "Report a bug", scrubbing the names of the people this session
    /// has loaded. Channel and group chat titles are left alone: they are
    /// topics, not names.
    fn report_bug(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut people: Vec<String> = self
            .conversations
            .iter()
            .filter(|c| c.kind == ConversationKind::Direct)
            .map(|c| c.title.clone())
            .collect();
        let authors = |rows: &[Message]| -> Vec<String> {
            rows.iter()
                .flat_map(|m| std::iter::once(m).chain(&m.replies))
                .map(|m| m.author.clone())
                .collect()
        };
        people.extend(authors(&self.rows));
        people.extend(authors(&self.thread_rows));
        people.extend(authors(&self.profile_rows));
        people.extend(self.profile.iter().map(|p| p.display_name.clone()));
        people.extend(self.avatars.keys().cloned());
        people.extend(self.typing.values().map(|(name, _)| name.clone()));
        let home = std::env::home_dir();
        let scrubber = crate::bug_report::Scrubber::new(home.as_deref(), people);
        crate::bug_report::ReportDialog::open(scrubber, crate::is_demo(), window, cx);
    }

    fn resync_soon(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.resync_pending, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESYNC_DELAY).await;
            this.update(cx, |this, cx| {
                this.resync_pending = false;
                tracing::info!("refetching after missed pushes");
                this.load_conversations(cx);
                if !this.showing_unreads && !this.showing_threads && !this.showing_timeline {
                    this.load_conversation(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn ring(&mut self, call: CallId, caller: String, group: bool, cx: &mut Context<Self>) {
        let rang = self.ringing.as_ref().is_some_and(|r| r.call == call)
            || self.ended_calls.contains(&call);
        if rang {
            return;
        }
        self.stop_ringing(cx);
        let ringing = Ringing {
            call: call.clone(),
            caller,
            group,
        };
        let in_app = self.answers_here(group);
        cx.show_system_notification(SystemNotification {
            tag: ringing.tag(),
            title: ringing.title().into(),
            body: if in_app { "" } else { "Answer it in Teams" }.into(),
            actions: vec![
                SystemNotificationAction {
                    id: ANSWER_ACTION.into(),
                    label: if in_app { "Answer" } else { "Open Teams" }.into(),
                },
                SystemNotificationAction {
                    id: DISMISS_ACTION.into(),
                    label: if in_app { "Decline" } else { "Dismiss" }.into(),
                },
            ],
        });
        self.ringing = Some(ringing);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RING_TIMEOUT).await;
            this.update(cx, |this, cx| {
                if this.ringing.as_ref().is_some_and(|r| r.call == call) {
                    this.stop_ringing(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn stop_ringing(&mut self, cx: &mut Context<Self>) {
        if let Some(ringing) = self.ringing.take() {
            cx.dismiss_system_notification(&ringing.tag());
            if self.ended_calls.len() == ENDED_CALLS_KEPT {
                self.ended_calls.pop_front();
            }
            self.ended_calls.push_back(ringing.call);
            cx.notify();
        }
    }

    /// Calls run in Snak only in a build with the `calls` feature, so the
    /// default build keeps handing them to Teams.
    fn calls_in_app(&self) -> bool {
        cfg!(feature = "calls") && self.backend.as_ref().is_some_and(|b| b.calls_in_app())
    }

    /// Answering in Snak needs the backend to support it too; Teams can
    /// place calls from Snak before it can answer them.
    fn answers_in_app(&self) -> bool {
        self.calls_in_app() && self.backend.as_ref().is_some_and(|b| b.answers_in_app())
    }

    /// Whether this ringing call is answered in Snak. Group calls still go
    /// to Teams, since Snak answers one-on-one calls only.
    fn answers_here(&self, group: bool) -> bool {
        self.answers_in_app() && !group
    }

    fn ringing_answers_here(&self) -> bool {
        self.ringing
            .as_ref()
            .is_some_and(|ringing| self.answers_here(ringing.group))
    }

    pub(crate) fn offers_sound_test(&self) -> bool {
        self.calls_in_app() && self.backend.as_ref().is_some_and(|b| b.offers_sound_test())
    }

    fn answer_call(&mut self, cx: &mut Context<Self>) {
        if self.ringing_answers_here() {
            self.answer_in_app(cx);
            return;
        }
        let url = self
            .ringing
            .as_ref()
            .zip(self.backend.as_ref())
            .and_then(|(ringing, backend)| backend.answer_url(&ringing.call));
        if let Some(url) = url {
            cx.open_url(&url);
        }
        self.stop_ringing(cx);
    }

    fn answer_in_app(&mut self, cx: &mut Context<Self>) {
        let (Some(backend), Some(ringing)) = (self.backend.clone(), self.ringing.as_ref()) else {
            return;
        };
        if self.active_call.is_some() {
            return;
        }
        let call = ringing.call.clone();
        self.active_call = Some(ActiveCall::new(Some(call.clone()), ringing.caller.clone()));
        self.stop_ringing(cx);
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let answered = call.clone();
            let result = io(async move { backend.answer(&answered).await }).await;
            this.update(cx, |this, cx| {
                if this.session != session {
                    return;
                }
                if let Err(e) = result {
                    if this.active_call.as_ref().is_some_and(|c| c.is(&call)) {
                        this.clear_call(cx);
                    }
                    this.show_error(e, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn decline_call(&mut self, cx: &mut Context<Self>) {
        if self.ringing_answers_here()
            && let (Some(backend), Some(ringing)) = (self.backend.clone(), self.ringing.as_ref())
        {
            let call = ringing.call.clone();
            cx.background_spawn(async move {
                if let Err(e) = io(async move { backend.decline(&call).await }).await {
                    tracing::warn!(error = %e, "declining the call failed");
                }
            })
            .detach();
        }
        self.stop_ringing(cx);
    }

    fn place_call_in_app(&mut self, conversation: ConversationId, cx: &mut Context<Self>) {
        let with = self
            .conversations
            .iter()
            .find(|c| c.id == conversation)
            .map(|c| c.title.clone())
            .unwrap_or_default();
        self.place_outgoing(Outgoing::Conversation(conversation), with, cx);
    }

    fn place_sound_test(&mut self, cx: &mut Context<Self>) {
        if self.offers_sound_test() {
            self.place_outgoing(Outgoing::SoundTest, "Sound test".into(), cx);
        }
    }

    fn place_outgoing(&mut self, to: Outgoing, with: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if self.active_call.is_some() {
            return;
        }
        self.active_call = Some(ActiveCall::new(None, with));
        cx.notify();
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let result = io(async move {
                match to {
                    Outgoing::Conversation(conversation) => backend.place_call(&conversation).await,
                    Outgoing::SoundTest => backend.place_sound_test_call().await,
                }
            })
            .await;
            this.update(cx, |this, cx| {
                if this.session != session {
                    return;
                }
                match result {
                    Ok(call) => {
                        if let Some(active) = this.active_call.as_mut()
                            && active.call.is_none()
                        {
                            active.call = Some(call);
                        }
                    }
                    Err(e) => {
                        this.clear_call(cx);
                        this.show_error(e, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn call_connected(&mut self, call: CallId, with: String, cx: &mut Context<Self>) {
        let Some(active) = self.active_call.as_mut() else {
            return;
        };
        if active.call.is_none() {
            active.call = Some(call.clone());
        }
        if !active.is(&call) || active.connected_at.is_some() {
            return;
        }
        if !with.is_empty() {
            active.with = with;
        }
        active.connected_at = Some(std::time::Instant::now());
        let watch_devices = self.chooses_devices();
        if watch_devices {
            self.refresh_devices(cx);
        }
        let Some(active) = self.active_call.as_mut() else {
            return;
        };
        if watch_devices {
            active._devices_tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(DEVICES_POLL).await;
                    if this
                        .update(cx, |this, cx| this.refresh_devices(cx))
                        .is_err()
                    {
                        return;
                    }
                }
            }));
        }
        active._tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        }));
        if self.video_in_calls() {
            let watched = call.clone();
            if let Some(active) = self.active_call.as_mut() {
                active._video_tick = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(VIDEO_POLL).await;
                        if this
                            .update(cx, |this, cx| this.show_remote_video(&watched, cx))
                            .is_err()
                        {
                            return;
                        }
                    }
                }));
            }
        }
        cx.notify();
    }

    fn video_in_calls(&self) -> bool {
        self.calls_in_app() && self.backend.as_ref().is_some_and(|b| b.video_in_calls())
    }

    /// Swaps in the newest pictures from both cameras, where they changed,
    /// and frees the ones they replace.
    fn show_remote_video(&mut self, call: &CallId, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.as_ref() else {
            return;
        };
        let remote = backend.remote_video(call);
        let local = backend.local_video(call);
        let camera_stopped = backend.camera_stopped(call);
        let Some(active) = self.active_call.as_mut().filter(|a| a.is(call)) else {
            return;
        };
        let remote_changed = swap_frame(&mut active.video, remote, Facing::AsSent, cx);
        let local_changed = swap_frame(&mut active.self_view, local, Facing::Mirrored, cx);
        if camera_stopped && active.camera_on {
            active.camera_on = false;
            self.release_camera(call.clone(), cx);
            self.show_error(
                ChatError::Other("The camera stopped sending pictures".into()),
                cx,
            );
            return;
        }
        if remote_changed || local_changed {
            cx.notify();
        }
    }

    /// Shows a call the backend already had connected when the app came
    /// up, as if it had been answered here.
    fn adopt_call(&mut self, call: CallId, with: String, cx: &mut Context<Self>) {
        if self.active_call.is_some() {
            return;
        }
        let camera_on = self
            .backend
            .as_ref()
            .is_some_and(|b| b.local_video(&call).is_some());
        let mut active = ActiveCall::new(Some(call.clone()), with.clone());
        active.camera_on = camera_on;
        self.active_call = Some(active);
        self.call_connected(call, with, cx);
    }

    /// Asks the backend which devices calls can use, for the device menu.
    /// Does nothing while a listing is already on its way.
    pub(crate) fn refresh_devices(&mut self, cx: &mut Context<Self>) {
        if self.devices_listing {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.devices_listing = true;
        let session = self.session;
        self.devices_task = Some(cx.spawn(async move |this, cx| {
            let listed = io(async move { backend.list_devices().await }).await;
            this.update(cx, |this, cx| {
                if this.session != session {
                    return;
                }
                this.devices_listing = false;
                match listed {
                    Ok(devices) => {
                        if devices != this.devices {
                            tracing::debug!(?devices, "call devices listed");
                            this.devices = devices;
                            this.devices_revision += 1;
                            this.refresh_palette_devices(cx);
                            cx.notify();
                        }
                    }
                    Err(e) => tracing::debug!(error = %e, "listing call devices failed"),
                }
            })
            .ok();
        }));
    }

    /// Hands the saved device choices to a freshly signed-in backend.
    fn apply_device_choices(&mut self, cx: &mut Context<Self>) {
        for kind in DeviceKind::ALL {
            if self.prefs.call_devices.get(kind).is_some() {
                self.send_device(kind, cx);
            }
        }
    }

    /// Tells the backend the current choice of `kind`, after whatever it
    /// is being told already.
    fn send_device(&mut self, kind: DeviceKind, cx: &mut Context<Self>) {
        if !self.devices_unsent.contains(&kind) {
            self.devices_unsent.push(kind);
        }
        if self.devices_sending {
            return;
        }
        self.devices_sending = true;
        let session = self.session;
        cx.spawn(async move |this, cx| {
            loop {
                let next = this
                    .update(cx, |this, _| {
                        if this.session != session {
                            return None;
                        }
                        let backend = this.backend.clone();
                        match (backend, this.devices_unsent.is_empty()) {
                            (Some(backend), false) => {
                                let kind = this.devices_unsent.remove(0);
                                let name = this.prefs.call_devices.get(kind).map(str::to_string);
                                Some((backend, kind, name))
                            }
                            _ => {
                                this.devices_sending = false;
                                None
                            }
                        }
                    })
                    .ok()
                    .flatten();
                let Some((backend, kind, name)) = next else {
                    return;
                };
                let sent = name.clone();
                let result = io(async move {
                    tokio::time::timeout(
                        DEVICE_SWITCH_TIMEOUT,
                        backend.set_device(kind, sent.as_deref()),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(ChatError::Other(format!(
                            "The {} took too long to switch",
                            kind.label().to_lowercase()
                        )))
                    })
                })
                .await;
                let current = this
                    .update(cx, |this, cx| {
                        if this.session != session {
                            return false;
                        }
                        this.device_sent(kind, name, result, cx);
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    return;
                }
            }
        })
        .detach();
    }

    /// What came of telling the backend to use `name` for `kind`. On an
    /// error the choice goes back to the last one that worked, which the
    /// backend went back to as well, unless the user picked again meanwhile.
    fn device_sent(
        &mut self,
        kind: DeviceKind,
        name: Option<String>,
        result: snak_chat::Result<()>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) => {
                self.devices_failed.remove(&kind);
                self.devices_working.set(kind, name);
            }
            Err(e) => {
                self.devices_failed.insert(kind);
                if self.prefs.call_devices.get(kind) == name.as_deref() {
                    let working = self.devices_working.get(kind).map(str::to_string);
                    self.update_prefs(cx, |p| p.call_devices.set(kind, working));
                    self.devices_revision += 1;
                    self.refresh_palette_devices(cx);
                }
                if kind == DeviceKind::Camera
                    && let Some(active) = self.active_call.as_mut()
                {
                    active.camera_on = false;
                }
                self.show_error(e, cx);
            }
        }
    }

    /// Grows when what the device settings show changes.
    pub(crate) fn devices_revision(&self) -> u64 {
        self.devices_revision
    }

    /// Calls run in Snak, so the user can pick the devices they use.
    pub(crate) fn chooses_devices(&self) -> bool {
        self.calls_in_app()
    }

    /// The kinds of device the user can pick: the camera only when calls
    /// carry video.
    pub(crate) fn device_kinds(&self) -> Vec<DeviceKind> {
        call_devices::kinds(self.video_in_calls())
    }

    pub(crate) fn device_options(&self, kind: DeviceKind) -> Vec<DeviceOption> {
        call_devices::options(&self.devices, &self.prefs.call_devices, kind)
    }

    /// Saves the choice of `kind` (`None`: the system default) and hands it
    /// to the backend, which reopens just that device in a running call.
    /// Picking the device already chosen does nothing, unless switching to
    /// it failed last time.
    pub(crate) fn choose_device(
        &mut self,
        kind: DeviceKind,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.prefs.call_devices.get(kind) == name.as_deref()
            && !self.devices_failed.contains(&kind)
        {
            return;
        }
        self.update_prefs(cx, |p| p.call_devices.set(kind, name));
        self.devices_revision += 1;
        self.refresh_palette_devices(cx);
        self.send_device(kind, cx);
    }

    /// Closes a camera that stopped on its own, so it doesn't stay open.
    fn release_camera(&mut self, call: CallId, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |_, _| {
            io(async move { backend.set_camera(&call, false).await })
                .await
                .ok();
        })
        .detach();
    }

    /// Ends the call locally: the bar goes and its last picture is freed.
    fn clear_call(&mut self, cx: &mut Context<Self>) -> Option<ActiveCall> {
        let mut active = self.active_call.take()?;
        for (_, image) in [active.video.take(), active.self_view.take()]
            .into_iter()
            .flatten()
        {
            cx.drop_image(image, None);
        }
        cx.notify();
        Some(active)
    }

    fn call_ended(&mut self, call: &CallId, cx: &mut Context<Self>) {
        if self.active_call.as_ref().is_some_and(|c| c.is(call)) {
            self.clear_call(cx);
        }
    }

    fn hang_up(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.clear_call(cx) else {
            return;
        };
        let (Some(backend), Some(call)) = (self.backend.clone(), active.call) else {
            return;
        };
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let result = io(async move { backend.hang_up(&call).await }).await;
            this.update(cx, |this, cx| {
                if let Err(e) = result
                    && this.session == session
                {
                    this.show_error(e, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(active) = self.active_call.as_mut() else {
            return;
        };
        let Some(call) = active.call.clone() else {
            return;
        };
        let muted = !active.muted;
        active.muted = muted;
        cx.notify();
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let target = call.clone();
            let result = io(async move { backend.set_muted(&target, muted).await }).await;
            this.update(cx, |this, cx| {
                if this.session != session {
                    return;
                }
                if let Err(e) = result {
                    if let Some(active) = this.active_call.as_mut()
                        && active.is(&call)
                    {
                        active.muted = !muted;
                    }
                    this.show_error(e, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn toggle_camera(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(active) = self.active_call.as_mut() else {
            return;
        };
        let Some(call) = active.call.clone() else {
            return;
        };
        let on = !active.camera_on;
        active.camera_on = on;
        cx.notify();
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let target = call.clone();
            let result = io(async move { backend.set_camera(&target, on).await }).await;
            this.update(cx, |this, cx| {
                if this.session != session {
                    return;
                }
                if let Err(e) = result {
                    if let Some(active) = this.active_call.as_mut()
                        && active.is(&call)
                    {
                        active.camera_on = !on;
                    }
                    this.show_error(e, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_call_video(&self) -> Option<impl IntoElement> {
        let active = self.active_call.as_ref()?;
        if active.video.is_none() && active.self_view.is_none() {
            return None;
        }
        let remote = active.video.as_ref().map(|(_, image)| image.clone());
        let own = active.self_view.as_ref().map(|(_, image)| image.clone());
        Some(
            div()
                .id("call-video")
                .relative()
                .flex()
                .justify_center()
                .h(px(CALL_VIDEO_HEIGHT))
                .bg(gpui_kit::black())
                .when_some(remote, |el, image| {
                    el.child(
                        img(ImageSource::Render(image))
                            .h_full()
                            .object_fit(ObjectFit::Contain),
                    )
                })
                .when_some(own, |el, image| {
                    el.child(
                        div()
                            .id("call-self-view")
                            .absolute()
                            .right_2()
                            .bottom_2()
                            .h(px(SELF_VIEW_HEIGHT))
                            .border_1()
                            .border_color(gpui_kit::white().opacity(0.6))
                            .child(
                                img(ImageSource::Render(image))
                                    .h_full()
                                    .object_fit(ObjectFit::Contain),
                            ),
                    )
                }),
        )
    }

    fn render_call_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let active = self.active_call.as_ref()?;
        let video = self.video_in_calls();
        let theme = cx.theme();
        let who = if active.with.is_empty() {
            "Call".to_string()
        } else {
            active.with.clone()
        };
        Some(
            h_flex()
                .id("call-bar")
                .px_3()
                .py_1p5()
                .gap_2()
                .items_center()
                .text_sm()
                .bg(theme.success.opacity(0.16))
                .border_b_1()
                .border_color(theme.success.opacity(0.5))
                .child(
                    Icon::new(gpui_kit::assets::IconName::Phone)
                        .small()
                        .text_color(theme.success),
                )
                .child(div().truncate().child(who))
                .child(
                    div()
                        .flex_1()
                        .text_color(theme.muted_foreground)
                        .child(active.status()),
                )
                .child(
                    Button::new("call-mute")
                        .small()
                        .outline()
                        .icon(Icon::new(if active.muted {
                            gpui_kit::assets::IconName::MicOff
                        } else {
                            gpui_kit::assets::IconName::Mic
                        }))
                        .label(if active.muted { "Unmute" } else { "Mute" })
                        .disabled(active.call.is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx))),
                )
                .when(video, |el| {
                    el.child(
                        Button::new("call-camera")
                            .small()
                            .outline()
                            .icon(Icon::new(if active.camera_on {
                                gpui_kit::assets::IconName::Video
                            } else {
                                gpui_kit::assets::IconName::VideoOff
                            }))
                            .label(if active.camera_on {
                                "Stop video"
                            } else {
                                "Start video"
                            })
                            .disabled(active.call.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_camera(cx))),
                    )
                })
                .when(self.chooses_devices(), |el| {
                    el.child(self.render_device_menu(cx))
                })
                .child(
                    Button::new("call-hang-up")
                        .small()
                        .danger()
                        .icon(Icon::new(gpui_kit::assets::IconName::PhoneOff))
                        .label("Hang up")
                        .on_click(cx.listener(|this, _, _, cx| this.hang_up(cx))),
                ),
        )
    }

    /// The in-call device menu: microphone, speaker and (with video)
    /// camera, each with the system default and every listed device.
    fn render_device_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let sections: Vec<(DeviceKind, Vec<DeviceOption>)> = self
            .device_kinds()
            .into_iter()
            .map(|kind| (kind, self.device_options(kind)))
            .collect();
        let button = Button::new("call-devices")
            .small()
            .outline()
            .icon(Icon::new(gpui_kit::assets::IconName::Settings2))
            .label("Devices")
            .tooltip("Choose microphone, speaker and camera")
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                let opened = view.clone();
                window.defer(cx, move |_, cx| {
                    opened.update(cx, |this, cx| this.refresh_devices(cx));
                });
                let mut menu = menu.min_w(260.);
                for (index, (kind, options)) in sections.iter().enumerate() {
                    if index > 0 {
                        menu = menu.separator();
                    }
                    menu = menu.label(kind.label());
                    for option in options {
                        let (kind, name) = (*kind, option.name.clone());
                        menu = menu.item(
                            PopupMenuItem::new(option.label.clone())
                                .checked(option.checked)
                                .on_click(window.listener_for(&view, move |this, _, _, cx| {
                                    this.choose_device(kind, name.clone(), cx)
                                })),
                        );
                    }
                }
                menu
            });
        div()
            .id("call-devices-area")
            .debug_selector(|| "call-devices".into())
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if *hovered {
                    this.refresh_devices(cx);
                }
            }))
            .child(button)
    }

    fn render_ringing(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let ringing = self.ringing.as_ref()?;
        let in_app = self.answers_here(ringing.group);
        let theme = cx.theme();
        Some(
            h_flex()
                .id("ringing")
                .px_3()
                .py_1p5()
                .gap_2()
                .items_center()
                .text_sm()
                .bg(theme.success.opacity(0.16))
                .border_b_1()
                .border_color(theme.success.opacity(0.5))
                .child(
                    Icon::new(gpui_kit::assets::IconName::Phone)
                        .small()
                        .text_color(theme.success),
                )
                .child(div().flex_1().truncate().child(ringing.title()))
                .child(
                    Button::new("ringing-answer")
                        .small()
                        .primary()
                        .label(if in_app { "Answer" } else { "Open Teams" })
                        .disabled(in_app && self.active_call.is_some())
                        .on_click(cx.listener(|this, _, _, cx| this.answer_call(cx))),
                )
                .child(
                    Button::new("ringing-dismiss")
                        .small()
                        .outline()
                        .label(if in_app { "Decline" } else { "Dismiss" })
                        .on_click(cx.listener(|this, _, _, cx| this.decline_call(cx))),
                ),
        )
    }

    fn setup_notifications(weak: WeakEntity<Self>, cx: &mut App) {
        cx.on_system_notification_response(move |response, cx| {
            let tag = response.tag.to_string();
            if tag.starts_with(CALL_TAG) {
                let action = response.action_id.as_deref();
                // The body brings Snak and its banner forward; only the button opens Teams.
                if action != Some(DISMISS_ACTION) {
                    cx.activate(true);
                }
                weak.update(cx, |this, cx| {
                    if !this.ringing.as_ref().is_some_and(|r| r.tag() == tag) {
                        return;
                    }
                    match action {
                        Some(DISMISS_ACTION) => this.decline_call(cx),
                        Some(ANSWER_ACTION) => this.answer_call(cx),
                        _ => {}
                    }
                })
                .ok();
                return;
            }
            if let Some(id) = tag.strip_prefix("msg:") {
                let id = ConversationId(id.to_string());
                cx.activate(true);
                if let Some(window) = cx.windows().into_iter().next() {
                    window
                        .update(cx, |_, window, cx| {
                            weak.update(cx, |this, cx| {
                                this.select(id, window, cx);
                            })
                            .ok();
                        })
                        .ok();
                }
            }
        });
    }

    fn maybe_notify(&self, conversation: &ConversationId, incoming: &IncomingMessage, cx: &App) {
        let Some(conv) = self.conversations.iter().find(|c| &c.id == conversation) else {
            return;
        };
        if self.is_muted(conv) {
            return;
        }
        let dominated =
            matches!(conv.kind, ConversationKind::Channel { .. }) && !incoming.mentions_me;
        if dominated {
            return;
        }
        const MAX_PREVIEW: usize = 120;
        let preview: String = incoming.preview.chars().take(MAX_PREVIEW).collect();
        let title: SharedString = match &conv.kind {
            ConversationKind::Channel { .. } => {
                format!("{} in #{}", incoming.author, conv.title).into()
            }
            _ => incoming.author.clone().into(),
        };
        let tag: SharedString = format!("msg:{}", conversation.0).into();
        cx.show_system_notification(SystemNotification {
            tag,
            title,
            body: preview.into(),
            actions: Vec::new(),
        });
    }

    // Updates

    fn listen(&mut self, backend: Arc<dyn ChatBackend>, cx: &mut Context<Self>) {
        self.events_task = Some(cx.spawn(async move |this, cx| {
            // The backend spawns its push task on the network runtime.
            let Ok(mut events) = io(async move { Ok(backend.subscribe()) }).await else {
                return;
            };
            while let Some(event) = events.recv().await {
                let alive = this.update(cx, |this, cx| this.on_event(event, cx));
                if alive.is_err() {
                    return;
                }
            }
        }));
    }

    fn on_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::MessagesChanged(id, hint) => {
                // A message arriving ends any typing indicator for it.
                self.typing.remove(&id);
                self.timeline.mark_stale(&id);
                if self.showing_timeline && self.timeline_task.is_none() {
                    self.load_timeline(cx);
                }
                if self.selected.as_ref() == Some(&id)
                    && !self.showing_unreads
                    && !self.showing_threads
                    && !self.showing_timeline
                {
                    self.refetch_soon(cx);
                } else if let Some(incoming) = hint {
                    self.maybe_notify(&id, &incoming, cx);
                }
                // Messages arriving in the profile panel's DM belong to it.
                if let Some(dm) = self.profile.as_ref().and_then(|p| p.dm.clone())
                    && dm == id
                {
                    let shown = self.profile_shown;
                    self.profile_refetch_task = self.fetch_profile(dm.0.clone(), shown, cx);
                }
            }
            Event::ConversationsChanged => self.load_conversations(cx),
            Event::Typing {
                conversation,
                user,
                stopped: true,
            } => {
                if self
                    .typing
                    .get(&conversation)
                    .is_some_and(|(who, _)| *who == user)
                {
                    self.typing.remove(&conversation);
                    cx.notify();
                }
            }
            Event::Typing {
                conversation,
                user,
                stopped: false,
            } => {
                self.typing.insert(
                    conversation,
                    (user, std::time::Instant::now() + TYPING_TIMEOUT),
                );
                cx.notify();
                // Repaint once it has expired, or the label stays until
                // something unrelated redraws.
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(TYPING_TIMEOUT).await;
                    this.update(cx, |_, cx| cx.notify()).ok();
                })
                .detach();
            }
            Event::PresenceChanged {
                user,
                presence,
                activity,
                last_online,
            } => {
                self.presences.insert(
                    user,
                    PresenceInfo {
                        availability: presence,
                        activity,
                        last_online,
                    },
                );
                cx.notify();
            }
            Event::Connected => {
                // Anything that happened while disconnected was missed.
                self.live = true;
                self.load_conversations(cx);
                self.load_avatars(cx);
                // Loading marks it read, so only when it's actually on screen.
                if !self.showing_unreads && !self.showing_threads && !self.showing_timeline {
                    self.load_conversation(cx);
                }
            }
            Event::MissedUpdates => self.resync_soon(cx),
            Event::Reconnecting => {
                tracing::info!("push down, falling back to polling");
                self.live = false;
                cx.notify();
            }
            Event::SessionExpired => self.session_expired(cx),
            Event::IncomingCall {
                call,
                caller,
                group,
            } => self.ring(call, caller, group, cx),
            Event::CallStopped(call) => {
                if self.ringing.as_ref().is_some_and(|r| r.call == call) {
                    self.stop_ringing(cx);
                }
            }
            Event::CallConnected { call, with } => self.call_connected(call, with, cx),
            Event::CallEnded(call) => self.call_ended(&call, cx),
            Event::CallDeviceFailed { call, message } => {
                if self.active_call.as_ref().is_some_and(|c| c.is(&call)) {
                    self.show_error(ChatError::Other(message), cx);
                }
            }
        }
    }

    fn start_polling(&mut self, cx: &mut Context<Self>) {
        self.poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let alive = this.update(cx, |this, cx| {
                    if this.live {
                        return;
                    }
                    this.load_conversations(cx);
                    if !this.showing_unreads {
                        this.load_conversation(cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
    }

    // Sidebar

    fn watch_meetings(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.meetings_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let started = this.update(cx, |this, _| {
                    this.meetings_attempted_at = Some(std::time::Instant::now());
                    this.meetings_in_flight = true;
                });
                if started.is_err() {
                    break;
                }
                let backend = backend.clone();
                let result = io(async move { backend.upcoming_meetings().await }).await;
                let alive = this.update(cx, |this, cx| {
                    this.meetings_in_flight = false;
                    this.take_meetings(result, cx);
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(MEETINGS_REFRESH).await;
            }
        }));
    }

    fn take_meetings(&mut self, result: snak_chat::Result<Vec<Meeting>>, cx: &mut Context<Self>) {
        match result {
            Ok(meetings) => {
                self.meetings = Rc::new(meetings);
                self.repaint_at_next_meeting_change(cx);
                cx.notify();
            }
            Err(e) => tracing::debug!(
                session_expired = matches!(e, ChatError::SessionExpired(_)),
                "upcoming meetings unavailable"
            ),
        }
    }

    /// Timers lag while the machine sleeps, so coming back to the window
    /// refetches a stale list and repaints "Now" and "Ended" right away.
    fn meetings_on_focus(&mut self, cx: &mut Context<Self>) {
        if self.backend.is_none() {
            return;
        }
        if meetings_due_on_focus(
            self.meetings_in_flight,
            self.meetings_attempted_at,
            std::time::Instant::now(),
        ) {
            self.watch_meetings(cx);
        }
        self.repaint_at_next_meeting_change(cx);
        cx.notify();
    }

    fn repaint_at_next_meeting_change(&mut self, cx: &mut Context<Self>) {
        let now = chrono::Utc::now();
        let cards: Vec<&Meeting> = self
            .rows
            .iter()
            .chain(self.thread_rows.iter())
            .flat_map(|m| std::iter::once(m).chain(m.replies.iter()))
            .chain(self.timeline_rows.iter().filter_map(|row| match row {
                timeline::Row::Message { message, .. } => Some(message),
                _ => None,
            }))
            .filter_map(|m| match &m.body {
                Body::Meeting(meeting) => Some(meeting.as_ref()),
                _ => None,
            })
            .collect();
        let Some(wait) = Meeting::next_change(self.meetings.iter().chain(cards), now)
            .and_then(|at| (at - now).to_std().ok())
        else {
            self.meeting_repaint_task = None;
            return;
        };
        self.meeting_repaint_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(wait + MEETING_CHANGE_SLACK)
                .await;
            this.update(cx, |this, cx| {
                cx.notify();
                this.repaint_at_next_meeting_change(cx);
            })
            .ok();
        }));
    }

    pub(crate) fn load_conversations(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        // Push sends a change for every message anywhere. Restarting the fetch
        // each time could starve it; instead one more fetch follows this one.
        if self.sidebar_loading {
            self.sidebar_dirty = true;
            return;
        }
        self.sidebar_loading = true;
        self.sidebar_task = Some(cx.spawn(async move |this, cx| {
            let result = io(async move { backend.conversations().await }).await;
            this.update(cx, |this, cx| {
                this.sidebar_loading = false;
                match result {
                    Ok(list) => {
                        this.conversations = list;
                        this.count_unread(cx);
                        cx.notify();
                    }
                    Err(e) => this.show_error(e, cx),
                }
                if std::mem::take(&mut this.sidebar_dirty) {
                    this.load_conversations(cx);
                }
            })
            .ok();
        }));
    }

    fn unread_to_count(&self) -> HashMap<ConversationId, Option<chrono::DateTime<chrono::Utc>>> {
        let open = self
            .selected
            .as_ref()
            .filter(|_| !self.showing_unreads && !self.showing_threads && !self.showing_timeline);
        self.conversations
            .iter()
            .filter(|c| {
                c.unread
                    && !self.is_muted(c)
                    && !self.prefs.hidden.contains(&c.id.0)
                    && open != Some(&c.id)
            })
            .map(|c| (c.id.clone(), c.last_activity))
            .collect()
    }

    fn count_unread(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let unread = self.unread_to_count();
        self.unread_counts
            .retain(|id, known| unread.get(id) == Some(&known.activity));
        if self.unread_counting {
            self.unread_counts_dirty = true;
            return;
        }
        let wanted: Vec<(ConversationId, Option<chrono::DateTime<chrono::Utc>>)> = unread
            .into_iter()
            .filter(|(id, _)| !self.unread_counts.contains_key(id))
            .collect();
        if wanted.is_empty() {
            return;
        }
        self.unread_counting = true;
        self.unread_count_task = Some(cx.spawn(async move |this, cx| {
            for batch in wanted.chunks(UNREAD_COUNTS_AT_ONCE) {
                let pending: Vec<_> = batch
                    .iter()
                    .map(|(id, _)| {
                        let backend = backend.clone();
                        let id = id.clone();
                        io(async move { backend.unread_count(&id).await })
                    })
                    .collect();
                let mut counts = Vec::with_capacity(pending.len());
                for count in pending {
                    counts.push(count.await);
                }
                let landed = this.update(cx, |this, cx| {
                    let still_unread = this.unread_to_count();
                    for ((id, activity), count) in batch.iter().zip(counts) {
                        if still_unread.get(id) != Some(activity) {
                            continue;
                        }
                        let count = match count {
                            Ok(count) => count.filter(|n| *n > 0),
                            Err(e) => {
                                tracing::debug!(error = %e, "unread count failed");
                                None
                            }
                        };
                        this.unread_counts.insert(
                            id.clone(),
                            UnreadCount {
                                activity: *activity,
                                count,
                            },
                        );
                    }
                    cx.notify();
                });
                if landed.is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.unread_counting = false;
                if std::mem::take(&mut this.unread_counts_dirty) {
                    this.count_unread(cx);
                }
            })
            .ok();
        }));
    }

    fn apply_appearance(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if Settings::get(cx).appearance == Appearance::System {
            Settings::apply(cx);
        }
    }

    fn cycle_appearance(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        Settings::update(cx, |s| s.appearance = s.appearance.next());
    }

    pub fn conversations(&self) -> &[Conversation] {
        &self.conversations
    }

    pub fn focus_main(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
    }

    fn toggle_pref_for_selected(&mut self, cx: &mut Context<Self>, change: fn(&mut Prefs, &str)) {
        if let Some(id) = self.selected.clone().filter(|_| !self.showing_unreads) {
            self.update_prefs(cx, |p| change(p, &id.0));
        }
    }

    fn set_all_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        if !collapsed {
            self.update_prefs(cx, |p| p.collapsed.clear());
            return;
        }
        // Every group, not just the visible ones: teams inside a collapsed
        // section don't render, but should still end up collapsed.
        let mut keys = vec!["starred".to_string(), "dms".to_string()];
        keys.extend(
            self.prefs
                .sections
                .iter()
                .map(|s| group_key("section", &s.name)),
        );
        keys.extend(
            self.conversations
                .iter()
                .filter_map(Conversation::group)
                .map(|g| team_key(&g.id)),
        );
        self.update_prefs(cx, |p| p.collapsed.extend(keys));
    }

    pub fn signed_in_as(&self) -> Option<String> {
        self.backend
            .as_ref()
            .map(|b| b.me().display_name.clone())
            .filter(|n| !n.is_empty())
    }

    /// Moves the saved login to wherever the settings now say. `previous`
    /// is the settings from before the change, restored if the move fails so
    /// the setting keeps pointing where the login still is.
    pub fn apply_credential_storage(&mut self, previous: Settings, cx: &mut Context<Self>) {
        let connector = self.connector.clone();
        let storage = Settings::get(cx).credential_storage();
        cx.spawn(async move |this, cx| {
            let result = io({
                let storage = storage.clone();
                async move { connector.set_credential_storage(storage).await }
            })
            .await;
            if let Err(e) = result {
                this.update(cx, |this, cx| {
                    // Unless a later change has moved on already.
                    if Settings::get(cx).credential_storage() == storage {
                        Settings::update(cx, |s| {
                            s.login_storage = previous.login_storage;
                            s.onepassword_account = previous.onepassword_account;
                        });
                    }
                    this.show_error(e, cx)
                })
                .ok();
            }
        })
        .detach();
    }

    pub fn service_name(&self) -> String {
        self.connector.service_name().to_string()
    }

    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        self.end_session(true, cx);
        self.begin_login(cx);
    }

    fn resize_handle(&self, edge: ResizeEdge, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .id(match edge {
                ResizeEdge::Sidebar => "resize-sidebar",
                ResizeEdge::Thread => "resize-thread",
            })
            .flex_none()
            .w(px(4.))
            .h_full()
            .cursor_col_resize()
            .hover(|s| s.bg(theme.primary.opacity(0.3)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let start_width = match edge {
                        ResizeEdge::Sidebar => this.sidebar_width(),
                        ResizeEdge::Thread => this.thread_width(),
                    };
                    this.resizing = Some(Resizing {
                        edge,
                        start_x: f32::from(event.position.x),
                        start_width,
                    });
                    cx.notify();
                }),
            )
    }

    fn on_resize_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(resizing) = &self.resizing else {
            return;
        };
        let delta = f32::from(event.position.x) - resizing.start_x;
        let (new_width, min, max) = match resizing.edge {
            ResizeEdge::Sidebar => (
                resizing.start_width + delta,
                MIN_SIDEBAR_WIDTH,
                MAX_SIDEBAR_WIDTH,
            ),
            ResizeEdge::Thread => (
                resizing.start_width - delta,
                MIN_THREAD_WIDTH,
                MAX_THREAD_WIDTH,
            ),
        };
        let clamped = new_width.clamp(min, max);
        match resizing.edge {
            ResizeEdge::Sidebar => self.prefs.sidebar_width = Some(clamped),
            ResizeEdge::Thread => self.prefs.thread_width = Some(clamped),
        }
        cx.notify();
    }

    fn on_resize_up(&mut self, cx: &mut Context<Self>) {
        if self.resizing.take().is_some() {
            let _ = self.prefs.save(self.connector.service_name());
            cx.notify();
        }
    }

    fn sidebar_width(&self) -> f32 {
        self.prefs
            .sidebar_width
            .unwrap_or(DEFAULT_SIDEBAR_WIDTH)
            .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
    }

    fn thread_width(&self) -> f32 {
        self.prefs
            .thread_width
            .unwrap_or(DEFAULT_THREAD_WIDTH)
            .clamp(MIN_THREAD_WIDTH, MAX_THREAD_WIDTH)
    }

    fn update_prefs(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Prefs)) {
        let excluded_before = self.prefs.timeline_excluded.clone();
        change(&mut self.prefs);
        if let Err(e) = self.prefs.save(self.connector.service_name()) {
            self.error = Some(format!("Could not save sidebar settings: {e}").into());
        }
        if self.prefs.timeline_excluded != excluded_before {
            self.apply_timeline_exclusions(cx);
        }
        cx.notify();
    }

    fn apply_timeline_exclusions(&mut self, cx: &mut Context<Self>) {
        let shown: HashSet<ConversationId> = self
            .conversations
            .iter()
            .filter(|c| self.in_timeline(c))
            .map(|c| c.id.clone())
            .collect();
        self.timeline.retain(|id| shown.contains(id));
        self.refresh_timeline_rows(cx);
        if self.showing_timeline {
            self.load_timeline(cx);
        }
    }

    fn in_timeline(&self, conversation: &Conversation) -> bool {
        let excluded = &self.prefs.timeline_excluded;
        !excluded.contains(&conversation.id.0)
            && conversation
                .group()
                .is_none_or(|g| !excluded.contains(&team_key(&g.id)))
    }

    fn new_section_dialog(
        &mut self,
        first_member: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.section_name.clone();
        input.update(cx, |state, cx| state.set_value("", window, cx));
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let input = input.clone();
            let view = view.clone();
            let first_member = first_member.clone();
            dialog
                .title("New section")
                .child(Input::new(&input))
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new()
                                .child(Button::new("cancel").label("Cancel").outline()),
                        )
                        .child(
                            DialogAction::new()
                                .child(Button::new("create").label("Create").primary()),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    let name = input.read(cx).value().to_string();
                    view.update(cx, |this, cx| {
                        this.update_prefs(cx, |p| p.add_section(&name, first_member.as_deref()))
                    });
                    true
                })
        });
        self.section_name
            .update(cx, |state, cx| state.focus(window, cx));
    }

    /// The local mute flag flips the service's own mute, so "Unmute" also
    /// works on something muted in Teams.
    fn is_muted(&self, conversation: &Conversation) -> bool {
        conversation.muted != self.prefs.muted.contains(&conversation.id.0)
    }

    /// Teams' availability words map to Slack-style dot colors; anything
    /// unknown gets the grey of Offline rather than nothing, so a status
    /// is never silently missing.
    fn presence_color(availability: &str, theme: &gpui_kit::component::Theme) -> Hsla {
        match availability {
            "Available" => theme.success,
            "Busy" | "DoNotDisturb" => theme.danger,
            "Away" | "BeRightBack" => theme.warning,
            _ => theme.muted_foreground,
        }
    }

    /// Who is typing in a conversation, if their indicator is still live.
    fn typing_in(&self, id: &ConversationId) -> Option<String> {
        let (user, until) = self.typing.get(id)?;
        (*until > std::time::Instant::now()).then(|| user.clone())
    }

    fn selected_conversation(&self) -> Option<&Conversation> {
        let id = self.selected.as_ref()?;
        self.conversations.iter().find(|c| &c.id == id)
    }

    fn query(&self, cx: &App) -> String {
        self.jump.read(cx).value().trim().to_string()
    }

    fn open_first_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.query(cx);
        // The top row the sidebar shows, not the backend's order.
        let first = self
            .sidebar_rows(&query, cx)
            .into_iter()
            .find_map(|row| match row {
                SidebarRow::Item { conversation, .. } => Some(conversation.id),
                SidebarRow::Header(_) => None,
            });
        if let Some(id) = first {
            self.jump
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.select(id, window, cx);
        }
    }

    fn jump_to(&mut self, _: &JumpTo, window: &mut Window, cx: &mut Context<Self>) {
        self.jump.update(cx, |state, cx| state.focus(window, cx));
    }

    // Conversations

    pub(crate) fn select(
        &mut self,
        id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.showing_unreads = false;
        self.showing_threads = false;
        self.showing_timeline = false;
        self.timeline_jump = None;
        if self.selected.as_ref() != Some(&id) {
            // Each conversation keeps its own unsent text, so switching never
            // carries a half-written message into the wrong place.
            let typed = self.composer.read(cx).draft(cx);
            let previous_for_thread = self.selected.clone();
            if let Some(previous) = self.selected.take() {
                put_draft(&mut self.drafts, previous, typed);
            }
            if self.thread_root.is_some() {
                // `selected` is already taken above, so restore it briefly.
                self.selected = previous_for_thread;
                self.put_away_thread_draft(window, cx);
                self.selected = None;
            }
            let draft = self.drafts.remove(&id).unwrap_or_default();
            self.composer
                .update(cx, |composer, cx| composer.set_draft(draft, window, cx));
            self.selected = Some(id);
            self.thread_root = None;
            self.older = None;
            self.older_task = None;
            self.image_viewer = None;
            self.set_rows(Vec::new(), cx);
        }
        self.composer
            .update(cx, |composer, cx| composer.focus(window, cx));
        self.load_conversation(cx);
    }

    fn load_conversation(&mut self, cx: &mut Context<Self>) {
        let (Some(backend), Some(id)) = (self.backend.clone(), self.selected.clone()) else {
            return;
        };
        self.conversation_task = Some(cx.spawn(async move |this, cx| {
            let requested = id.clone();
            let result = io(async move { backend.messages(&id).await }).await;
            this.update(cx, |this, cx| {
                // The user may have moved on while this was loading.
                if this.selected.as_ref() != Some(&requested) {
                    return;
                }
                match result {
                    Ok(page) => {
                        let fetched_first = page.messages.first().map(|m| m.id.clone());
                        // Trimming moves row 0, which resets the scroller to
                        // the bottom; only a reader already there won't feel it.
                        let cap = (!this.scroller.read(cx).is_scrolled_up()).then_some(MAX_ROWS);
                        let rows = keep_older_rows(&this.rows, page.messages, cap);
                        this.older = older_after_refetch(
                            &this.rows,
                            &rows,
                            fetched_first.as_ref(),
                            this.older.take(),
                            page.older,
                        );
                        this.set_rows(rows, cx);
                        this.update_preview(&requested);
                        this.mark_read(&requested, cx);
                    }
                    Err(e) => this.show_error(e, cx),
                }
            })
            .ok();
        }));
    }

    /// The reader has scrolled as high as the loaded rows go, so the page
    /// before them loads; one fetch at a time.
    fn check_older(&mut self, cx: &mut Context<Self>) {
        if !self.top_seen.get() || self.older_task.is_some() || self.older.is_none() {
            return;
        }
        // Rows the scroller renders above the screen (its overdraw) can put
        // the latch without the reader having scrolled; only a reader away
        // from the live edge is scrolling up.
        if !self.scroller.read(cx).is_scrolled_up() {
            return;
        }
        let (Some(backend), Some(id), Some(older)) = (
            self.backend.clone(),
            self.selected.clone(),
            self.older.clone(),
        ) else {
            return;
        };
        self.older_task = Some(cx.spawn(async move |this, cx| {
            let requested = id.clone();
            let used = older.clone();
            let result = io(async move { backend.older_messages(&id, &older).await }).await;
            this.update(cx, |this, cx| {
                this.older_task = None;
                // The reader may have moved on while this was loading; the
                // cursor belonged to that conversation.
                if this.selected.as_ref() != Some(&requested) {
                    this.older = None;
                    return;
                }
                // A refetch meanwhile trimmed the rows this page would sit
                // in front of and swapped the cursor; prepending would
                // leave a gap.
                if this.older.as_deref() != Some(used.as_str()) {
                    return;
                }
                match result {
                    Ok(page) => this.prepend_rows(page, &used, cx),
                    // The latch drops too, so a failed page doesn't retry on
                    // every render; the reader scrolling again brings it back.
                    Err(e) => {
                        this.top_seen.set(false);
                        this.show_error(e, cx)
                    }
                }
            })
            .ok();
        }));
    }

    /// Older messages go in front of the timeline, keeping the reader's
    /// place in it.
    fn prepend_rows(&mut self, page: MessagesPage, used: &str, cx: &mut Context<Self>) {
        let MessagesPage { messages, older } = page;
        // A page can lap rows already here, e.g. when the service reshuffled
        // them; each id shows once.
        let ids: std::collections::HashSet<MessageId> =
            self.rows.iter().map(|m| m.id.clone()).collect();
        let mut older_rows: Vec<Message> = messages
            .into_iter()
            .filter(|m| !ids.contains(&m.id))
            .collect();
        older_rows.sort_by_key(|m| m.sent_at);
        self.older = older_after_prepend(used, older, !older_rows.is_empty());
        let Some(older_rows) = (!older_rows.is_empty()).then_some(older_rows) else {
            // A page of only filtered events or repeats still moves the
            // cursor back; row 0 is still on screen, so the next page goes
            // now rather than waiting for another scroll.
            self.check_older(cx);
            return;
        };
        let count = older_rows.len();
        let rows: Vec<Message> = older_rows
            .into_iter()
            .chain(self.rows.iter().cloned())
            .collect();
        self.scroller
            .update(cx, |state, cx| state.prepend(count, cx));
        self.rows = Rc::new(rows);
        self.repaint_at_next_meeting_change(cx);
        // The prepended rows are the new top, so the page before them
        // belongs on screen once the reader gets there.
        self.top_seen.set(false);
        self.load_images(cx);
        cx.notify();
    }

    /// Only conversations the service still calls unread get a request, so
    /// refetches of an already-read conversation stay free.
    fn update_preview(&mut self, id: &ConversationId) {
        let last = self
            .rows
            .iter()
            .rev()
            .flat_map(|m| std::iter::once(m).chain(m.replies.iter().rev()))
            .find(|m| !m.pending && !matches!(m.body, Body::Deleted));
        if let Some(preview) = last.and_then(message_preview)
            && let Some(conversation) = self.conversations.iter_mut().find(|c| &c.id == id)
        {
            conversation.preview = Some(preview);
        }
    }

    fn mark_read(&mut self, id: &ConversationId, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(conversation) = self.conversations.iter_mut().find(|c| &c.id == id) else {
            return;
        };
        if !conversation.unread {
            return;
        }
        conversation.unread = false;
        self.unread_counts.remove(id);
        let id = id.clone();
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let result = io(async move { backend.mark_read(&id).await }).await;
            if let Err(e) = result {
                this.update(cx, |this, cx| {
                    if this.session == session {
                        this.show_error(e, cx);
                    } else {
                        tracing::debug!(error = %e, "ignoring a mark-read error from an ended session");
                    }
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
    }

    fn set_rows(&mut self, mut rows: Vec<Message>, cx: &mut Context<Self>) {
        // Drop local copies once the service has them; give up after a while
        // so a message lost in transit doesn't sit there as sending forever.
        const PENDING_TIMEOUT_SECS: i64 = 120;
        let now = chrono::Utc::now();
        let selected = self.selected.clone();
        // Oldest first, so each server copy goes to the send it belongs to.
        let mut claimed = std::collections::HashSet::new();
        self.pending.retain(|p| {
            let fresh = p
                .message
                .sent_at
                .is_some_and(|t| (now - t).num_seconds() < PENDING_TIMEOUT_SECS);
            // Rows only say anything about the conversation they came from.
            let here = Some(&p.conversation) == selected.as_ref();
            let copy = here.then(|| arrival(&rows, p, &claimed)).flatten();
            if let Some(id) = &copy {
                claimed.insert(id.clone());
            }
            fresh && copy.is_none()
        });
        rows.retain(|m| !m.pending);
        for row in &mut rows {
            row.replies.retain(|m| !m.pending);
        }
        for p in self
            .pending
            .iter()
            .filter(|p| Some(&p.conversation) == self.selected.as_ref())
        {
            match &p.reply_to {
                None => rows.push(p.message.clone()),
                Some(root) => {
                    if let Some(post) = rows.iter_mut().find(|m| &m.id == root) {
                        post.replies.push(p.message.clone());
                    }
                }
            }
        }
        // Rows replaced wholesale, so where they now sit says nothing about
        // the reader having scrolled up; the latch returns when rows render.
        self.top_seen.set(false);
        sync_scroller(&self.scroller, &self.rows, &rows, cx);
        self.rows = Rc::new(rows);
        self.repaint_at_next_meeting_change(cx);
        self.load_images(cx);
        self.collect_threads();

        if let Some(root_id) = self.thread_root.clone() {
            match self.rows.iter().find(|r| r.id == root_id).map(thread_rows) {
                Some(thread) => {
                    sync_scroller(&self.thread_scroller, &self.thread_rows, &thread, cx);
                    self.thread_rows = Rc::new(thread);
                }
                // An empty page is a load in progress; a loaded page without
                // the root means the post is gone, so the panel goes too.
                None if !self.rows.is_empty() => {
                    self.stash_drafts(cx);
                    self.thread_root = None;
                    self.thread_rows = Rc::default();
                    self.reset_thread_composer = true;
                    self.refocus_main = true;
                }
                None => {}
            }
        }
        cx.notify();
    }

    /// Starts fetching every image in the loaded messages that isn't cached yet.
    fn load_images(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        const RETRY_AFTER: Duration = Duration::from_secs(60);
        let mut wanted: Vec<String> = self
            .rows
            .iter()
            .chain(self.thread_rows.iter())
            .chain(self.profile_rows.iter())
            .flat_map(|m| std::iter::once(m).chain(m.replies.iter()))
            .flat_map(|m| m.images.iter().map(|i| i.url.clone()))
            .filter(|url| match self.images.borrow().get(url) {
                None => true,
                // A blip or an expired token shouldn't hide an image for the whole session.
                Some(ImageState::Failed(at)) => at.elapsed() > RETRY_AFTER,
                Some(_) => false,
            })
            .collect();
        wanted.sort();
        wanted.dedup();
        for url in wanted {
            self.images
                .borrow_mut()
                .insert(url.clone(), ImageState::Loading);
            let backend = backend.clone();
            cx.spawn(async move |this, cx| {
                let cached = cx
                    .background_executor()
                    .spawn({
                        let url = url.clone();
                        async move { crate::image_cache::read(&url) }
                    })
                    .await;
                let bytes = match cached {
                    Some(bytes) => bytes,
                    None => {
                        let fetched = {
                            let url = url.clone();
                            io(async move { backend.image(&url).await }).await
                        };
                        match fetched {
                            Ok(bytes) => {
                                let save_url = url.clone();
                                let save_bytes = bytes.clone();
                                cx.background_executor()
                                    .spawn(async move {
                                        crate::image_cache::write(&save_url, &save_bytes);
                                    })
                                    .detach();
                                bytes
                            }
                            Err(e) => {
                                tracing::warn!(url = crate::log::redact_url(&url), error = %e, "image failed");
                                this.update(cx, |this, cx| {
                                    this.images.borrow_mut().insert(
                                        url,
                                        ImageState::Failed(std::time::Instant::now()),
                                    );
                                    cx.notify();
                                })
                                .ok();
                                return;
                            }
                        }
                    }
                };
                let state = match image_format(&bytes) {
                    Some(format) => {
                        let size = image::ImageReader::new(std::io::Cursor::new(&bytes))
                            .with_guessed_format()
                            .ok()
                            .and_then(|r| r.into_dimensions().ok());
                        let still = (format == ImageFormat::Gif)
                            .then(|| first_frame_png(&bytes))
                            .flatten();
                        ImageState::Ready(LoadedImage {
                            data: Arc::new(Image::from_bytes(format, bytes)),
                            size,
                            still,
                        })
                    }
                    None => {
                        tracing::warn!(
                            url = crate::log::redact_url(&url),
                            magic = ?&bytes[..bytes.len().min(8)],
                            "image in an unknown format"
                        );
                        ImageState::Failed(std::time::Instant::now())
                    }
                };
                this.update(cx, |this, cx| {
                    this.images.borrow_mut().insert(url, state);
                    this.scroller.update(cx, |s, cx| s.remeasure(cx));
                    this.thread_scroller.update(cx, |s, cx| s.remeasure(cx));
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    fn open_thread(&mut self, root_id: MessageId, window: &mut Window, cx: &mut Context<Self>) {
        if self.thread_root.as_ref() != Some(&root_id) {
            self.put_away_thread_draft(window, cx);
            if let Some(conversation) = self.selected.clone()
                && let Some(draft) = self.thread_drafts.remove(&(conversation, root_id.clone()))
            {
                self.thread_composer
                    .update(cx, |composer, cx| composer.set_draft(draft, window, cx));
            }
        }
        let thread = self
            .rows
            .iter()
            .find(|r| r.id == root_id)
            .map(thread_rows)
            .unwrap_or_default();
        self.thread_scroller
            .update(cx, |state, cx| state.reset(thread.len(), cx));
        self.thread_rows = Rc::new(thread);
        self.thread_root = Some(root_id);
        self.thread_composer
            .update(cx, |composer, cx| composer.focus(window, cx));
        cx.notify();
    }

    // Removing the focused composer would leave key presses with no target
    // under this view, which silently disables every shortcut.
    fn close_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.searching {
            self.close_search(window, cx);
            return;
        }
        // Escape closes the topmost thing first, and the viewer sits over
        // every panel.
        if self.image_viewer.is_some() {
            self.close_image_viewer(window, cx);
            return;
        }
        // Escape reaches here from the main composer too; with no thread
        // open there's nothing to close and focus must stay put.
        if self.thread_root.is_none() {
            self.close_profile(window, cx);
            return;
        }
        self.put_away_thread_draft(window, cx);
        self.thread_root = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Opens the profile panel for whoever `key` names: a DM conversation, a
    /// member id, a mention link.
    /// Fetches the photo of every DM partner without one yet, so the sidebar
    /// can show them without a profile opened first.
    fn load_avatars(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let partners: Vec<(String, String)> = self
            .conversations
            .iter()
            .filter(|conversation| matches!(conversation.kind, ConversationKind::Direct))
            .filter(|conversation| {
                !self.avatars.contains_key(&conversation.title)
                    && !self.avatar_pending.contains(&conversation.title)
            })
            .map(|conversation| (conversation.id.0.clone(), conversation.title.clone()))
            .collect::<Vec<_>>();
        for (id, name) in partners {
            self.avatar_pending.insert(name.clone());
            let name = name.clone();
            let backend = backend.clone();
            cx.spawn(async move |this, cx| {
                let photo = io(async move { backend.person(&id).await })
                    .await
                    .ok()
                    .flatten()
                    .and_then(|person| person.photo)
                    .and_then(|bytes| {
                        image_format(&bytes)
                            .map(|format| Arc::new(Image::from_bytes(format, bytes)))
                    });
                this.update(cx, |this, cx| {
                    if let Some(photo) = photo {
                        this.avatars.insert(name.clone(), photo);
                    } else {
                        // No photo, or no person: stop asking for this one.
                        this.avatar_pending.remove(&name);
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    fn open_profile(&mut self, key: String, cx: &mut Context<Self>) {
        self.profile_opened += 1;
        let opened = self.profile_opened;
        self.profile_task = self.fetch_profile(key, opened, cx);
    }

    fn fetch_profile(
        &mut self,
        key: String,
        opened: u64,
        cx: &mut Context<Self>,
    ) -> Option<Task<()>> {
        let backend = self.backend.clone()?;
        Some(cx.spawn(async move |this, cx| {
            let result = io(async move {
                // A fetch that failed is not the same as nobody: log it so a
                // token refresh race or a blip isn't silent.
                let person = match backend.person(&key).await {
                    Ok(Some(person)) => person,
                    Ok(None) => return Ok(None),
                    Err(error) => {
                        tracing::warn!(%error, "profile panel person fetch failed");
                        return Err(error);
                    }
                };
                let rows = match person.dm.as_ref() {
                    Some(dm) => backend
                        .messages(dm)
                        .await
                        .map(|page| page.messages)
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                Ok(Some((person, rows)))
            })
            .await;
            this.update(cx, |this, cx| match result.ok().flatten() {
                _ if this.profile_opened != opened => {}
                Some((person, rows)) => {
                    sync_scroller(&this.profile_scroller, &this.profile_rows, &rows, cx);
                    if let Some(photo) = person
                        .photo
                        .as_ref()
                        .and_then(|bytes| image_format(bytes).map(|format| (format, bytes)))
                    {
                        this.avatars.insert(
                            person.display_name.clone(),
                            Arc::new(Image::from_bytes(photo.0, photo.1.to_vec())),
                        );
                    }
                    this.profile = Some(person);
                    this.profile_rows = Rc::new(rows);
                    this.profile_shown = opened;
                    cx.notify();
                }
                None => {
                    // The shown profile stays; let its DM refetches land again.
                    this.profile_shown = opened;
                    tracing::debug!("profile panel found nobody");
                }
            })
            .ok();
        }))
    }

    fn open_image_viewer(
        &mut self,
        images: Vec<ImageRef>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if images.is_empty() {
            return;
        }
        let count = images.len();
        self.image_viewer = Some(ImageViewer {
            images,
            index: index.min(count - 1),
        });
        // A focused composer would keep the keys meant for the viewer.
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn step_image(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(viewer) = self.image_viewer.as_mut() else {
            return;
        };
        let Some(next) = viewer.index.checked_add_signed(delta) else {
            return;
        };
        if next < viewer.images.len() {
            viewer.index = next;
            cx.notify();
        }
    }

    fn close_image_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.image_viewer.is_none() {
            return;
        }
        self.image_viewer = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn close_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A first open still loading counts too: closing must stop it landing.
        self.profile_opened += 1;
        self.profile_task = None;
        self.profile_refetch_task = None;
        if self.profile.take().is_none() {
            return;
        }
        self.profile_rows = Rc::default();
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn collect_threads(&mut self) {
        let Some(me_id) = self.backend.as_ref().map(|b| b.me().id.clone()) else {
            return;
        };
        let Some(conversation_id) = self.selected.clone() else {
            return;
        };
        let conversation = self.conversations.iter().find(|c| c.id == conversation_id);
        let Some(conversation) = conversation else {
            return;
        };
        if !conversation.is_channel() {
            return;
        }
        let channel_title = conversation.title.clone();
        let team_name = conversation.group().map(|g| g.name.clone());
        self.my_threads
            .retain(|t| t.conversation != conversation_id);
        for post in self.rows.iter() {
            if post.replies.is_empty() {
                continue;
            }
            let i_posted = post.author_id.as_deref() == Some(&me_id);
            let i_replied = post
                .replies
                .iter()
                .any(|r| r.author_id.as_deref() == Some(&me_id));
            if !i_posted && !i_replied {
                continue;
            }
            let last_reply = post.replies.last();
            let preview_text = match &post.body {
                Body::Html(html) => strip_tags(html),
                Body::Text(text) => text.clone(),
                _ => String::new(),
            };
            let preview: String = preview_text.chars().take(120).collect();
            self.my_threads.push(ThreadEntry {
                conversation: conversation_id.clone(),
                root_id: post.id.clone(),
                channel_title: channel_title.clone(),
                team_name: team_name.clone(),
                author: post.author.clone(),
                preview,
                reply_count: post.replies.len(),
                last_activity: last_reply.and_then(|r| r.sent_at).or(post.sent_at),
            });
        }
        self.my_threads
            .sort_by_key(|t| std::cmp::Reverse(t.last_activity));
    }

    fn show_unreads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.showing_unreads = true;
        self.showing_threads = false;
        self.showing_timeline = false;
        self.timeline_jump = None;
        if self.thread_root.is_some() {
            self.put_away_thread_draft(window, cx);
        }
        self.thread_root = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn show_threads(&mut self, _: &ShowThreads, window: &mut Window, cx: &mut Context<Self>) {
        self.showing_threads = true;
        self.showing_unreads = false;
        self.showing_timeline = false;
        self.timeline_jump = None;
        if self.thread_root.is_some() {
            self.put_away_thread_draft(window, cx);
        }
        self.thread_root = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn show_timeline(&mut self, _: &ShowTimeline, window: &mut Window, cx: &mut Context<Self>) {
        self.showing_timeline = true;
        self.showing_unreads = false;
        self.showing_threads = false;
        if self.thread_root.is_some() {
            self.put_away_thread_draft(window, cx);
        }
        self.thread_root = None;
        window.focus(&self.focus, cx);
        self.load_timeline(cx);
        cx.notify();
    }

    fn open_search(&mut self, _: &SearchMessages, window: &mut Window, cx: &mut Context<Self>) {
        self.searching = true;
        self.search_results.clear();
        self.search_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.search_input
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.searching {
            return;
        }
        self.searching = false;
        self.search_results.clear();
        self.search_task = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn run_search(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let query = self.search_input.read(cx).value().trim().to_string();
        if query.is_empty() {
            self.search_results.clear();
            cx.notify();
            return;
        }
        let conversations = self.conversations.clone();
        self.search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(300))
                .await;
            let result = io(async move { backend.search(&query, 20).await }).await;
            this.update(cx, |this, cx| match result {
                Ok(mut results) => {
                    for r in &mut results {
                        if r.conversation_title.is_empty() {
                            r.conversation_title = conversations
                                .iter()
                                .find(|c| c.id == r.conversation)
                                .map(|c| c.title.clone())
                                .unwrap_or_default();
                        }
                    }
                    this.search_results = results;
                    cx.notify();
                }
                Err(e) => this.show_error(e, cx),
            })
            .ok();
        }));
    }

    fn open_first_search_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(result) = self.search_results.first().cloned() {
            self.searching = false;
            self.search_results.clear();
            self.search_task = None;
            self.select(result.conversation, window, cx);
        }
    }

    fn load_timeline(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let mut active: Vec<Conversation> = self
            .conversations
            .iter()
            .filter(|c| !c.service_hidden)
            .filter(|c| c.last_activity.is_some())
            .filter(|c| self.in_timeline(c))
            .cloned()
            .collect();
        active.sort_by_key(|c| std::cmp::Reverse(c.last_activity));
        active.truncate(TIMELINE_CONVERSATIONS);
        let wanted: Vec<(
            ConversationId,
            String,
            Option<chrono::DateTime<chrono::Utc>>,
        )> = active
            .iter()
            .filter(|c| self.timeline.needs_newest(&c.id, c.last_activity))
            .map(|c| {
                let title = match c.group() {
                    Some(g) => format!("#{} ({})", c.title, g.name),
                    None if c.is_channel() => format!("#{}", c.title),
                    None => c.title.clone(),
                };
                (c.id.clone(), title, c.last_activity)
            })
            .collect();
        if wanted.is_empty() {
            self.timeline_loading = false;
            return;
        }
        self.timeline_loading = true;
        self.timeline_task = Some(cx.spawn(async move |this, cx| {
            for batch in wanted.chunks(TIMELINE_FETCHES_AT_ONCE) {
                let pending: Vec<_> = batch
                    .iter()
                    .map(|(id, _, _)| {
                        let backend = backend.clone();
                        let id = id.clone();
                        io(async move { backend.messages(&id).await })
                    })
                    .collect();
                let mut pages = Vec::with_capacity(pending.len());
                for page in pending {
                    pages.push(page.await);
                }
                let landed = this.update(cx, |this, cx| {
                    for ((id, title, activity), page) in batch.iter().zip(pages) {
                        match page {
                            Ok(page) => {
                                this.timeline
                                    .add_newest(id.clone(), title.clone(), *activity, page)
                            }
                            Err(e) => tracing::debug!(error = %e, "timeline page failed"),
                        }
                    }
                    this.refresh_timeline_rows(cx);
                });
                if landed.is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.timeline_loading = false;
                this.timeline_task = None;
                this.continue_timeline_jump(cx);
                this.check_timeline_older(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    fn refresh_timeline_rows(&mut self, cx: &mut Context<Self>) {
        let rows = self.timeline.rows();
        let top = self.timeline_list.logical_scroll_top();
        let at_top = top.item_ix == 0 && top.offset_in_item <= px(0.);
        let change = if at_top {
            timeline::Change::Reset
        } else {
            timeline::change(&self.timeline_rows, &rows)
        };
        match change {
            timeline::Change::Reset => self.timeline_list.reset(rows.len()),
            timeline::Change::Splice {
                replace_front,
                insert_front,
                append,
            } => {
                self.timeline_list.splice(0..replace_front, insert_front);
                let end = self.timeline_list.item_count();
                self.timeline_list.splice(end..end, append);
            }
        }
        self.timeline_rows = Rc::new(rows);
        self.repaint_at_next_meeting_change(cx);
        cx.notify();
    }

    fn check_timeline_older(&mut self, cx: &mut Context<Self>) {
        let top = self.timeline_list.logical_scroll_top().item_ix;
        if !self.showing_timeline
            || self.timeline_older_task.is_some()
            || top + TIMELINE_ROWS_BEFORE_END < self.timeline_rows.len()
        {
            return;
        }
        self.fetch_timeline_older(cx);
    }

    fn jump_timeline_to(&mut self, day: chrono::NaiveDate, cx: &mut Context<Self>) {
        self.timeline_jump = Some(day);
        self.continue_timeline_jump(cx);
    }

    fn continue_timeline_jump(&mut self, cx: &mut Context<Self>) {
        let Some(day) = self.timeline_jump else {
            return;
        };
        if self.timeline_loading || self.timeline_older_task.is_some() {
            return;
        }
        if !self.timeline.shows_day(day) && !self.timeline.holding_back(1).is_empty() {
            self.fetch_timeline_older(cx);
            return;
        }
        self.timeline_jump = None;
        let target = timeline::first_row_from(&self.timeline_rows, day)
            .unwrap_or_else(|| self.timeline_rows.len().saturating_sub(1));
        self.timeline_list.scroll_to(ListOffset {
            item_ix: target,
            offset_in_item: px(0.),
        });
        self.check_timeline_older(cx);
        cx.notify();
    }

    fn fetch_timeline_older(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let batch = self.timeline.holding_back(TIMELINE_FETCHES_AT_ONCE);
        if batch.is_empty() {
            return;
        }
        self.timeline_older_task = Some(cx.spawn(async move |this, cx| {
            let pending: Vec<_> = batch
                .iter()
                .map(|(id, cursor)| {
                    let backend = backend.clone();
                    let (id, cursor) = (id.clone(), cursor.clone());
                    io(async move { backend.older_messages(&id, &cursor).await })
                })
                .collect();
            let mut pages = Vec::with_capacity(pending.len());
            for page in pending {
                pages.push(page.await);
            }
            this.update(cx, |this, cx| {
                this.timeline_older_task = None;
                let mut failed = None;
                for ((id, cursor), page) in batch.iter().zip(pages) {
                    match page {
                        Ok(page) => this.timeline.add_older(id, cursor, page),
                        Err(e) => failed = Some(e),
                    }
                }
                this.refresh_timeline_rows(cx);
                if let Some(e) = failed {
                    this.timeline_jump = None;
                    this.show_error(e, cx);
                } else if this.timeline_jump.is_some() {
                    this.continue_timeline_jump(cx);
                } else {
                    this.check_timeline_older(cx);
                }
            })
            .ok();
        }));
    }

    fn send(&mut self, in_thread: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(backend), Some(id)) = (self.backend.clone(), self.selected.clone()) else {
            return;
        };
        let input = if in_thread {
            self.thread_composer.clone()
        } else {
            self.composer.clone()
        };
        let draft = input.read(cx).draft(cx).trimmed();
        if draft.text.is_empty() {
            return;
        }
        let (html, shown, mentions) =
            crate::composer_mentions::message_html(&draft, is_safe_link, |index, mention| {
                backend.mention_html(index, mention)
            });
        input.update(cx, |composer, cx| composer.set_markdown("", window, cx));
        let reply_to = if in_thread {
            self.thread_root.clone()
        } else {
            None
        };

        // Shown at once; the service's own copy replaces it when it shows up.
        self.next_pending += 1;
        let me = backend.me().clone();
        let local = Message {
            id: MessageId(format!("pending-{}", self.next_pending)),
            author: me.display_name.clone(),
            author_id: Some(me.id.clone()),
            sent_at: Some(chrono::Utc::now()),
            body: Body::Html(shown),
            edited: false,
            reactions: Vec::new(),
            images: Vec::new(),
            replies: Vec::new(),
            pending: true,
            mentions_me: false,
        };
        let local_id = local.id.clone();
        let seen = self
            .rows
            .iter()
            .flat_map(|m| std::iter::once(m).chain(m.replies.iter()))
            .filter(|m| !m.pending)
            .map(|m| m.id.clone())
            .collect();
        self.pending.push(Pending {
            conversation: id.clone(),
            reply_to: reply_to.clone(),
            message: local,
            seen,
        });
        let rows = (*self.rows).clone();
        self.set_rows(rows, cx);

        let started = std::time::Instant::now();
        let sent_to = id.clone();
        let sent_in_thread = reply_to.clone();
        let session = self.session;
        cx.spawn_in(window, async move |this, cx| {
            let sent = draft.text.clone();
            let result = io(async move {
                backend
                    .send_html(&id, reply_to.as_ref(), &html, &sent, &mentions)
                    .await
            })
            .await;
            this.update_in(cx, |this, window, cx| match result {
                // The session it was sent from is gone. A sign-out threw its
                // text away; an expiry keeps unsent text, and the composer
                // was already emptied, so this text goes back into its draft.
                Err(_) if this.session != session => {
                    if this.drafts_cleared <= session {
                        this.keep_unsent(&sent_to, in_thread, sent_in_thread.clone(), &draft);
                    }
                    tracing::debug!("a send from an ended session failed");
                }
                Ok(()) if this.session != session => {}
                Ok(()) => {
                    tracing::debug!(elapsed_ms = started.elapsed().as_millis() as u64, "sent");
                    this.refetch_soon(cx);
                }
                Err(e) => {
                    this.pending.retain(|p| p.message.id != local_id);
                    let rows = (*this.rows).clone();
                    this.set_rows(rows, cx);
                    // Nothing typed is lost: back into the box it came from if
                    // that's still on screen and empty, otherwise into its draft.
                    let same_place = this.selected.as_ref() == Some(&sent_to)
                        && (!in_thread || this.thread_root == sent_in_thread);
                    if same_place {
                        let input = if in_thread {
                            this.thread_composer.clone()
                        } else {
                            this.composer.clone()
                        };
                        let current = input.read(cx).draft(cx);
                        let restored = join_drafts(&draft, &current);
                        input.update(cx, |composer, cx| composer.set_draft(restored, window, cx));
                    } else {
                        this.keep_unsent(&sent_to, in_thread, sent_in_thread.clone(), &draft);
                    }
                    this.show_error(e, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Teams' read endpoints lag a few seconds behind writes, so one refetch
    /// right after sending often misses the new message.
    fn refetch_soon(&mut self, cx: &mut Context<Self>) {
        const DELAYS_MS: [u64; 4] = [0, 1500, 4000, 10000];
        // A burst of push events would otherwise keep cancelling the fetch at
        // delay 0 before it finishes; within a second, the running schedule covers it.
        let conversation = self.selected.clone();
        if let Some((started_for, at)) = &self.refetch_started
            && *started_for == conversation
            && at.elapsed() < Duration::from_secs(1)
        {
            return;
        }
        self.refetch_started = Some((conversation.clone(), std::time::Instant::now()));
        self.refetch_task = Some(cx.spawn(async move |this, cx| {
            let mut waited = 0;
            for delay in DELAYS_MS {
                cx.background_executor()
                    .timer(Duration::from_millis(delay - waited))
                    .await;
                waited = delay;
                let still_here = this
                    .update(cx, |this, cx| {
                        let same = this.selected == conversation
                            && !this.showing_unreads
                            && !this.showing_timeline;
                        if same {
                            this.load_conversation(cx);
                        }
                        same
                    })
                    .unwrap_or(false);
                if !still_here {
                    return;
                }
            }
        }));
    }

    fn edit_last(&mut self, _: &EditLastMessage, window: &mut Window, cx: &mut Context<Self>) {
        let me_id = match self.backend.as_ref().map(|b| b.me().id.clone()) {
            Some(id) => id,
            None => return,
        };
        let in_thread = self
            .thread_composer
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let in_main = self.composer.read(cx).focus_handle(cx).is_focused(window);
        if !in_main && !in_thread {
            return;
        }
        let composer = if in_thread {
            &self.thread_composer
        } else {
            &self.composer
        };
        if !composer.read(cx).markdown(cx).trim().is_empty() {
            return;
        }
        let messages: Vec<&Message> = if in_thread {
            self.thread_rows
                .iter()
                .flat_map(|m| std::iter::once(m).chain(m.replies.iter()))
                .collect()
        } else {
            self.rows
                .iter()
                .flat_map(|m| std::iter::once(m).chain(m.replies.iter()))
                .collect()
        };
        let last = messages.into_iter().rev().find(|m| {
            m.author_id.as_deref() == Some(&me_id)
                && !m.pending
                && matches!(m.body, Body::Html(_) | Body::Text(_))
        });
        let Some(last) = last else {
            return;
        };
        let plain = match &last.body {
            Body::Html(html) => strip_tags(html),
            Body::Text(text) => text.clone(),
            _ => return,
        };
        self.edit_message(last.id.clone(), plain, window, cx);
    }

    fn edit_message(
        &mut self,
        message_id: MessageId,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(backend), Some(conversation)) = (self.backend.clone(), self.selected.clone())
        else {
            return;
        };
        let edit_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder("Edit message")
        });
        edit_input.update(cx, |state, cx| state.set_value(text, window, cx));
        let edit_input_focus = edit_input.clone();
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let edit_input = edit_input.clone();
            let view = view.clone();
            let message_id = message_id.clone();
            let backend = backend.clone();
            let conversation = conversation.clone();
            dialog
                .title("Edit message")
                .child(Textarea::new(&edit_input))
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new()
                                .child(Button::new("cancel").label("Cancel").outline()),
                        )
                        .child(
                            DialogAction::new().child(Button::new("save").label("Save").primary()),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    let new_text = edit_input.read(cx).value().trim().to_string();
                    if new_text.is_empty() {
                        return true;
                    }
                    view.update(cx, |this, cx| {
                        this.do_edit(
                            backend.clone(),
                            conversation.clone(),
                            message_id.clone(),
                            new_text,
                            cx,
                        );
                    });
                    true
                })
        });
        edit_input_focus.update(cx, |state, cx| state.focus(window, cx));
    }

    fn do_edit(
        &mut self,
        backend: Arc<dyn ChatBackend>,
        conversation: ConversationId,
        message_id: MessageId,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let result =
                io(async move { backend.edit(&conversation, &message_id, &text).await }).await;
            this.update(cx, |this, cx| match result {
                Ok(()) if this.session == session => this.refetch_soon(cx),
                Ok(()) => {}
                Err(e) if this.session == session => this.show_error(e, cx),
                Err(_) => {}
            })
            .ok();
        })
        .detach();
    }

    fn delete_message(
        &mut self,
        message_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(backend), Some(conversation)) = (self.backend.clone(), self.selected.clone())
        else {
            return;
        };
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let message_id = message_id.clone();
            let backend = backend.clone();
            let conversation = conversation.clone();
            dialog
                .title("Delete message")
                .child(
                    div()
                        .text_sm()
                        .child("Are you sure you want to delete this message?"),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new()
                                .child(Button::new("cancel").label("Cancel").outline()),
                        )
                        .child(
                            DialogAction::new()
                                .child(Button::new("delete").label("Delete").primary()),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    view.update(cx, |this, cx| {
                        this.do_delete(
                            backend.clone(),
                            conversation.clone(),
                            message_id.clone(),
                            cx,
                        );
                    });
                    true
                })
        });
    }

    fn do_delete(
        &mut self,
        backend: Arc<dyn ChatBackend>,
        conversation: ConversationId,
        message_id: MessageId,
        cx: &mut Context<Self>,
    ) {
        let session = self.session;
        cx.spawn(async move |this, cx| {
            let result = io(async move { backend.delete(&conversation, &message_id).await }).await;
            this.update(cx, |this, cx| match result {
                Ok(()) if this.session == session => this.refetch_soon(cx),
                Ok(()) => {}
                Err(e) if this.session == session => this.show_error(e, cx),
                Err(_) => {}
            })
            .ok();
        })
        .detach();
    }

    fn reacting(&self, cx: &Context<Self>) -> Option<Reacting> {
        let backend = self.backend.as_ref()?;
        let quick = backend.quick_reactions();
        let any_emoji = backend
            .emoji_reaction_key(PROBE_EMOJI.0, PROBE_EMOJI.1)
            .is_some();
        let weak = cx.entity().downgrade();
        let picking_weak = weak.clone();
        Some(Reacting {
            quick,
            picker: any_emoji.then(|| self.reaction_picker.clone()),
            picking: self.reaction_target.clone(),
            on_pick: Rc::new(
                move |target: Option<MessageId>, _: &mut Window, cx: &mut App| {
                    picking_weak
                        .update(cx, |this, cx| {
                            this.reaction_target = target;
                            cx.notify();
                        })
                        .ok();
                },
            ),
            on_react: Rc::new(
                move |id: MessageId,
                      key: String,
                      emoji: String,
                      on: bool,
                      _: &mut Window,
                      cx: &mut App| {
                    weak.update(cx, |this, cx| this.set_reaction(id, key, emoji, on, cx))
                        .ok();
                },
            ),
        })
    }

    /// The key of a chip already showing `glyph` on the message, so picking
    /// that emoji joins it rather than adding a second chip under another key.
    fn chip_key(&self, id: &MessageId, glyph: &str) -> Option<String> {
        [&self.rows, &self.thread_rows]
            .into_iter()
            .flat_map(|rows| rows.iter())
            .flat_map(|row| std::iter::once(row).chain(row.replies.iter()))
            .find(|m| &m.id == id)?
            .reactions
            .iter()
            .find(|r| same_emoji(&r.emoji, glyph))
            .map(|r| r.key.clone())
    }

    fn set_reaction(
        &mut self,
        message_id: MessageId,
        key: String,
        emoji: String,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        let (Some(backend), Some(conversation)) = (self.backend.clone(), self.selected.clone())
        else {
            return;
        };
        for rows in [&mut self.rows, &mut self.thread_rows] {
            if let Some(message) = find_row(Rc::make_mut(rows).as_mut_slice(), &message_id) {
                message.set_my_reaction(&key, &emoji, on);
            }
        }
        for scroller in [&self.scroller, &self.thread_scroller] {
            scroller.update(cx, |state, cx| state.remeasure(cx));
        }
        cx.notify();

        let session = self.session;
        cx.spawn(async move |this, cx| {
            let result = io(async move {
                if on {
                    backend.react(&conversation, &message_id, &key).await
                } else {
                    backend.unreact(&conversation, &message_id, &key).await
                }
            })
            .await;
            this.update(cx, |this, cx| {
                if this.session != session {
                    return;
                }
                if let Err(e) = result {
                    this.show_error(e, cx);
                }
                this.refetch_soon(cx);
            })
            .ok();
        })
        .detach();
    }

    fn start_call(&mut self, cx: &mut Context<Self>) {
        let (Some(backend), Some(id)) = (&self.backend, &self.selected) else {
            return;
        };
        if self.calls_in_app() {
            let id = id.clone();
            self.place_call_in_app(id, cx);
            return;
        }
        if let Some(url) = backend.call_url(id) {
            cx.open_url(&url);
        }
    }
}

#[cfg_attr(test, derive(Clone))]
struct Pending {
    conversation: ConversationId,
    reply_to: Option<MessageId>,
    message: Message,
    /// Messages already shown when this was sent; none of them can be its copy,
    /// however close in time, so sending the same text twice works.
    seen: std::collections::HashSet<MessageId>,
}

/// Whether the service's copy of a locally sent message is in `rows`:
/// same author, same text, sent within a couple of minutes.
#[cfg(test)]
fn arrived(rows: &[Message], pending: &Pending) -> bool {
    arrival(rows, pending, &std::collections::HashSet::default()).is_some()
}

/// The service's copy of `pending` in `rows`, if any, skipping copies another
/// pending message already claimed: two quick sends of the same text must
/// each get their own copy.
fn arrival(
    rows: &[Message],
    pending: &Pending,
    claimed: &std::collections::HashSet<MessageId>,
) -> Option<MessageId> {
    let want = match &pending.message.body {
        Body::Text(text) => collapse_whitespace(text),
        Body::Html(html) => visible_text(html),
        _ => return None,
    };
    if want.is_empty() {
        return None;
    }
    let candidates: Vec<&Message> = match &pending.reply_to {
        None => rows.iter().collect(),
        Some(root) => rows
            .iter()
            .filter(|m| &m.id == root)
            .flat_map(|m| m.replies.iter())
            .collect(),
    };
    candidates
        .into_iter()
        .filter(|m| !m.pending && !pending.seen.contains(&m.id) && !claimed.contains(&m.id))
        .find(|m| {
            m.author_id == pending.message.author_id
            // An older copy of the same text is an earlier message, not this
            // one; a little slack covers clock skew against the server.
            && match (m.sent_at, pending.message.sent_at) {
                (Some(server), Some(local)) => (-30..180).contains(&(server - local).num_seconds()),
                _ => false,
            }
            && match &m.body {
                Body::Html(html) => visible_text(html) == want,
                Body::Text(t) => collapse_whitespace(t) == want,
                _ => false,
            }
        })
        .map(|m| m.id.clone())
}

/// Bounds memory over a long session; older pages the reader scrolled to
/// can go past it until they're back at the bottom.
const MAX_ROWS: usize = 2000;

/// A refetch returns the newest page only. When a new message pushes the
/// oldest off, keep the rows already shown so the list grows at the end
/// instead of shifting, which would jump the reader to the bottom.
fn keep_older_rows(old: &[Message], new: Vec<Message>, cap: Option<usize>) -> Vec<Message> {
    let Some(first) = new.first() else {
        return new;
    };
    let ids: std::collections::HashSet<&MessageId> = new.iter().map(|m| &m.id).collect();
    let mut merged: Vec<Message> = old
        .iter()
        .filter(|m| !m.pending && !ids.contains(&m.id))
        .filter(|m| match (m.sent_at, first.sent_at) {
            (Some(a), Some(b)) => a < b,
            _ => false,
        })
        .cloned()
        .collect();
    // Past the cap only the fresh page stays, so the rows line up with its
    // cursor; trimming part of the history would leave no cursor for the
    // rows just above what's kept.
    if cap.is_some_and(|cap| merged.len() + new.len() > cap) {
        return new;
    }
    merged.extend(new);
    merged
}

/// Rows kept from before the refetched page came from earlier pages, so
/// the cursor that reached them still points past the oldest one; the
/// fresh page's cursor would only serve rows already shown.
fn older_after_refetch(
    old: &[Message],
    merged: &[Message],
    fetched_first: Option<&MessageId>,
    current: Option<String>,
    fetched: Option<String>,
) -> Option<String> {
    let oldest_kept = merged.first().filter(|m| Some(&m.id) != fetched_first);
    match (oldest_kept, old.first()) {
        (Some(kept), Some(oldest)) if kept.id == oldest.id => current,
        _ => fetched,
    }
}

/// An empty page ends paging only when the service stops handing out a
/// cursor or hands back the one just used, so it can't loop in place.
fn older_after_prepend(used: &str, older: Option<String>, any_new: bool) -> Option<String> {
    older.filter(|next| any_new || next != used)
}

fn put_draft<K: std::hash::Hash + Eq>(drafts: &mut HashMap<K, Draft>, key: K, draft: Draft) {
    if draft.is_blank() {
        drafts.remove(&key);
    } else {
        drafts.insert(key, draft);
    }
}

/// Puts failed text back without dropping what's been typed since.
fn join_drafts(failed: &Draft, current: &Draft) -> Draft {
    match (failed.is_blank(), current.is_blank()) {
        (_, true) => failed.clone(),
        (true, false) => current.clone(),
        (false, false) => current.clone().joined("\n\n", failed.clone()),
    }
}

fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    html_escape::decode_html_entities(&out).into_owned()
}

fn message_preview(message: &Message) -> Option<String> {
    const MAX_CHARS: usize = 160;
    let text = match &message.body {
        Body::Html(html) => strip_tags(html),
        Body::Text(text) => text.clone(),
        Body::Event(text) => text.clone(),
        Body::Meeting(meeting) => format!("Meeting: {}", meeting.display_title()),
        Body::Deleted => return None,
    };
    let line = text.lines().find(|l| !l.trim().is_empty())?.trim();
    let line: String = line.chars().take(MAX_CHARS).collect();
    Some(format!("{}: {line}", message.author))
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn visible_text(html: &str) -> String {
    const BREAKS: [&str; 10] = [
        "br",
        "p",
        "div",
        "li",
        "ul",
        "ol",
        "pre",
        "blockquote",
        "tr",
        "td",
    ];
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(len) = rest[start..].find('>') else {
            rest = &rest[start..];
            break;
        };
        let tag = &rest[start + 1..start + len];
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        if BREAKS.iter().any(|b| b.eq_ignore_ascii_case(name)) {
            out.push(' ');
        }
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    collapse_whitespace(&html_escape::decode_html_entities(&out))
}

fn thread_rows(root: &Message) -> Vec<Message> {
    let mut head = root.clone();
    head.replies = Vec::new();
    std::iter::once(head)
        .chain(root.replies.iter().cloned())
        .collect()
}

// A refetch returns the whole page; only touch the scroller when rows changed,
// so the reader's position survives.
fn same_emoji(a: &str, b: &str) -> bool {
    let bare = |s: &str| s.chars().filter(|&c| c != '\u{fe0f}').collect::<String>();
    bare(a) == bare(b)
}

fn find_row<'a>(rows: &'a mut [Message], id: &MessageId) -> Option<&'a mut Message> {
    for row in rows {
        if &row.id == id {
            return Some(row);
        }
        if let Some(reply) = row.replies.iter_mut().find(|r| &r.id == id) {
            return Some(reply);
        }
    }
    None
}

fn sync_scroller(
    scroller: &Entity<MessageScrollerState>,
    old: &[Message],
    new: &[Message],
    cx: &mut App,
) {
    // Pending rows sit at the end and get swapped for the service's copy,
    // so they don't count against the prefix; that swap is a remeasure.
    let confirmed: Vec<&MessageId> = old.iter().filter(|m| !m.pending).map(|m| &m.id).collect();
    let same_prefix =
        confirmed.len() <= new.len() && confirmed.iter().zip(new).all(|(a, b)| *a == &b.id);
    scroller.update(cx, |state, cx| {
        if same_prefix && new.len() > old.len() {
            state.append(new.len() - old.len(), cx);
            // Rows already shown may have changed too, e.g. an edit or a reaction.
            state.remeasure(cx);
        } else if same_prefix && new.len() == old.len() {
            state.remeasure(cx);
        } else {
            state.reset(new.len(), cx);
        }
    });
}

fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|word| word.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

fn avatar_color(name: &str) -> Hsla {
    let hash = name
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    hsla((hash % 360) as f32 / 360., 0.45, 0.45, 1.)
}

/// Slack-style marker for a message that @mentions you: a tint and an accent bar.
fn mentioned<E: Styled>(el: E, cx: &App) -> E {
    let accent = cx.theme().warning;
    el.bg(accent.opacity(0.10))
        .border_l_2()
        .border_color(accent)
}

/// What a meeting card needs beyond its message: the service to name on
/// the button, and the calendar to borrow a join link and end time from.
#[derive(Clone)]
struct MeetingContext {
    service: SharedString,
    calendar: Rc<Vec<Meeting>>,
}

/// A meeting posted into a conversation: what, when, and a way in while
/// it hasn't ended.
fn meeting_card(
    meeting: &Meeting,
    id: &MessageId,
    context: &MeetingContext,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let now = chrono::Utc::now();
    let timed = match meeting.ends_at {
        Some(_) => meeting,
        None => meeting.match_in(&context.calendar).unwrap_or(meeting),
    };
    let status = if timed.has_ended(now) {
        Some("Ended")
    } else if timed.is_live(now) {
        Some("Now")
    } else {
        None
    };
    let service = &context.service;
    let join = meeting
        .join_url_from(&context.calendar)
        .filter(|_| !timed.has_ended(now))
        .map(str::to_string);
    h_flex()
        .max_w(px(460.))
        .gap_3()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .child(
            div()
                .flex_none()
                .text_color(theme.muted_foreground)
                .child(Icon::new(IconName::Calendar).small()),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .truncate()
                        .child(meeting.display_title().to_string()),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(timed.time_label(now))
                        .when_some(status, |el, status| el.child(status)),
                ),
        )
        .when_some(join, |el, url| {
            el.child(
                Button::new(SharedString::from(format!("join-{}", id.0)))
                    .small()
                    .primary()
                    .label(format!("Join in {service}"))
                    .on_click(move |_, _, cx| open_join_url(&url, cx)),
            )
        })
        .into_any_element()
}

/// Opens a meeting link, which came from the server, only when it is
/// plain `https://`.
fn open_join_url(url: &str, cx: &mut App) {
    if snak_chat::is_https_url(url) {
        cx.open_url(url);
    } else {
        tracing::warn!("blocked a meeting link that isn't https");
    }
}

/// Coming back to the window fetches the calendar again only when the
/// last fetch started a while ago, whether it worked or not, and isn't
/// still running, so switching windows never piles up requests. One that
/// has run for minutes is taken as hung and replaced.
fn meetings_due_on_focus(
    in_flight: bool,
    attempted_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    let wait = if in_flight {
        MEETINGS_HUNG_AFTER
    } else {
        MEETINGS_STALE_ON_FOCUS
    };
    attempted_at.is_none_or(|at| now.saturating_duration_since(at) >= wait)
}

/// The next meetings for the sidebar: those not ended, soonest first.
fn upcoming(meetings: &[Meeting], now: chrono::DateTime<chrono::Utc>) -> Vec<&Meeting> {
    meetings
        .iter()
        .filter(|m| !m.has_ended(now))
        .take(UPCOMING_SHOWN)
        .collect()
}

fn is_safe_link(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    !rest.is_empty()
        && matches!(
            scheme.to_ascii_lowercase().as_str(),
            "https" | "http" | "mailto" | "msteams"
        )
}

/// The image viewer: one message's images, the one clicked shown large.
struct ImageViewer {
    images: Vec<ImageRef>,
    index: usize,
}

/// One person's live state, kept under their display name.
#[derive(Clone)]
struct PresenceInfo {
    availability: String,
    activity: Option<String>,
    last_online: Option<String>,
}

/// Teams' activity words in something a person reads, or None when the
/// activity only repeats the availability shown next to it.
fn activity_text(activity: &str, availability: &str) -> Option<String> {
    if activity.eq_ignore_ascii_case(availability) {
        return None;
    }
    Some(match activity {
        "InACall" | "InACallPresentation" => "in a call".into(),
        "InAMeeting" | "InAMeetingPresentation" => "in a meeting".into(),
        "Presenting" => "presenting".into(),
        "Working" => "working".into(),
        other => other.to_lowercase(),
    })
}

/// When a person was last seen, from Teams' UTC timestamp.
fn last_online_text(iso: &str) -> Option<String> {
    let seen = chrono::DateTime::parse_from_rfc3339(iso).ok()?;
    // Teams' never-online sentinel parses fine and reads as centuries ago.
    if chrono::Datelike::year(&seen) < 2000 {
        return None;
    }
    let minutes = chrono::Utc::now()
        .signed_duration_since(seen)
        .num_minutes()
        .max(0);
    Some(if minutes < 1 {
        "just now".into()
    } else if minutes < 60 {
        format!("{minutes} min ago")
    } else if minutes < 24 * 60 {
        format!("{} h ago", minutes / 60)
    } else {
        format!("{} d ago", minutes / (24 * 60))
    })
}

fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some(ImageFormat::Png),
        [0xFF, 0xD8, 0xFF, ..] => Some(ImageFormat::Jpeg),
        [b'G', b'I', b'F', b'8', ..] => Some(ImageFormat::Gif),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some(ImageFormat::Webp),
        [b'B', b'M', ..] => Some(ImageFormat::Bmp),
        _ => None,
    }
}

/// Fits the image into the timeline, keeping its aspect ratio. The real size
/// wins once known; until then the sender's reported size reserves space.
fn image_size(image: &ImageRef, actual: Option<(u32, u32)>) -> (f32, f32) {
    const MAX_W: f32 = 360.;
    const MAX_H: f32 = 300.;
    let reported = match (image.width, image.height) {
        // The attributes come from other people's messages; "inf" parses as f32.
        (Some(w), Some(h)) if w.is_finite() && h.is_finite() && w > 0. && h > 0. => Some((w, h)),
        _ => None,
    };
    let (w, h) = actual
        .filter(|(w, h)| *w > 0 && *h > 0)
        .map(|(w, h)| (w as f32, h as f32))
        .or(reported)
        .unwrap_or((240., 160.));
    let scale = (MAX_W / w).min(MAX_H / h).min(1.);
    (w * scale, h * scale)
}

/// Fits the image into the viewer's `max_w` by `max_h`, the window less its
/// margins. Never scaled up: a small image blown up only shows its pixels.
fn viewer_image_size(
    image: &ImageRef,
    actual: Option<(u32, u32)>,
    max_w: f32,
    max_h: f32,
) -> (f32, f32) {
    // A tiny window must not turn into a zero or negative size.
    let (max_w, max_h) = (max_w.max(64.), max_h.max(64.));
    let reported = match (image.width, image.height) {
        (Some(w), Some(h)) if w.is_finite() && h.is_finite() && w > 0. && h > 0. => Some((w, h)),
        _ => None,
    };
    let (w, h) = actual
        .filter(|(w, h)| *w > 0 && *h > 0)
        .map(|(w, h)| (w as f32, h as f32))
        .or(reported)
        .unwrap_or((240., 160.));
    let scale = (max_w / w).min(max_h / h).min(1.);
    (w * scale, h * scale)
}

fn render_images(
    row: &Message,
    images: &ImageCache,
    gif_toggles: &GifToggles,
    open_image_viewer: OpenImageViewer,
    cx: &App,
) -> Option<AnyElement> {
    if row.images.is_empty() {
        return None;
    }
    let theme = cx.theme();
    let cache = images.borrow();
    let mut list = h_flex().flex_wrap().gap_2().pt_1();
    for (position, image) in row.images.iter().enumerate() {
        let state = cache.get(&image.url);
        let actual = match state {
            Some(ImageState::Ready(loaded)) => loaded.size,
            _ => None,
        };
        let (w, h) = image_size(image, actual);
        // Sized to the image itself, so there's no letterboxing inside the frame.
        let frame = div().w(px(w)).h(px(h)).rounded_md().overflow_hidden();
        list = list.child(match state {
            Some(ImageState::Ready(loaded)) if loaded.still.is_none() => {
                let open_image_viewer = open_image_viewer.clone();
                let images: Vec<ImageRef> = row.images.to_vec();
                let index = position;
                frame
                    .id(ElementId::Name(format!("image-{}", image.url).into()))
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        open_image_viewer(images.clone(), index, window, cx)
                    })
                    .child(
                        img(ImageSource::Image(loaded.data.clone()))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    )
                    .into_any_element()
            }
            Some(ImageState::Ready(loaded)) => {
                let still = loaded.still.clone().unwrap_or_else(|| loaded.data.clone());
                let toggled = gif_toggles.borrow().contains(&image.url);
                let playing = Settings::get(cx).autoplay_gifs != toggled;
                let url = image.url.clone();
                let toggles = gif_toggles.clone();
                let open_image_viewer = open_image_viewer.clone();
                let images: Vec<ImageRef> = row.images.to_vec();
                let index = position;
                // A click opens the viewer like any image; the badge keeps the
                // in-place play and pause, so a looping GIF can still be stopped
                // without leaving the chat.
                let badge = div()
                    .id(ElementId::Name(format!("gif-toggle-{}", image.url).into()))
                    .absolute()
                    .left_2()
                    .bottom_2()
                    .px_1p5()
                    .rounded_sm()
                    .bg(hsla(0., 0., 0., 0.6))
                    .text_color(white())
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .flex()
                    .items_center()
                    .gap_0p5()
                    .child(
                        Icon::new(if playing {
                            IconName::Pause
                        } else {
                            IconName::Play
                        })
                        .xsmall(),
                    )
                    .child("GIF")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        let mut toggles = toggles.borrow_mut();
                        if !toggles.remove(&url) {
                            toggles.insert(url.clone());
                        }
                        window.refresh();
                    });
                frame
                    .id(ElementId::Name(format!("gif-{}", image.url).into()))
                    .relative()
                    .cursor_pointer()
                    .child(
                        // GPUI keeps the GIF frame counter in element state, which needs an id.
                        img(ImageSource::Image(if playing {
                            loaded.data.clone()
                        } else {
                            still
                        }))
                        .id(ElementId::Name(image.url.clone().into()))
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                    )
                    .child(badge)
                    .on_click(move |_, window, cx| {
                        open_image_viewer(images.clone(), index, window, cx)
                    })
                    .into_any_element()
            }
            Some(ImageState::Failed(_)) => frame
                .bg(theme.muted)
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Image unavailable")
                .into_any_element(),
            _ => frame.bg(theme.muted).into_any_element(),
        });
    }
    Some(list.into_any_element())
}

fn message_text(view: TextView, dark: bool, open_profile: OpenProfile) -> TextView {
    // Message HTML is written by other people; a click must not open file:,
    // smb: or some app's custom scheme.
    view.on_link_click(move |url, _, window, cx| {
        // Mentions open the person's profile panel.
        if let Some(key) = url.strip_prefix("snak://mention/") {
            open_profile(key.to_string(), window, cx);
        } else if is_safe_link(url) {
            cx.open_url(url);
        } else {
            tracing::warn!(scheme = url.split(':').next().unwrap_or(""), "blocked link");
        }
    })
    .style(TextViewStyle {
        // Chat messages are mostly one-line paragraphs; document spacing
        // makes every line look double-spaced.
        paragraph_gap: rems(0.2),
        highlight_theme: if dark {
            HighlightTheme::default_dark()
        } else {
            HighlightTheme::default_light()
        },
        ..TextViewStyle::default()
    })
    .selectable(true)
}

#[allow(clippy::too_many_arguments)]
fn render_row(
    row: &Message,
    previous: Option<&Message>,
    on_thread: Option<OnThread>,
    on_edit: Option<OnEdit>,
    on_delete: Option<OnDelete>,
    reacting: Option<Reacting>,
    me_id: Option<&str>,
    open_profile: OpenProfile,
    index: usize,
    images: &ImageCache,
    gif_toggles: &GifToggles,
    avatars: &HashMap<String, Arc<Image>>,
    open_image_viewer: OpenImageViewer,
    meetings: &MeetingContext,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let continues = previous.is_some_and(|p| row.continues(p));

    let body = match &row.body {
        Body::Html(html) => {
            let segments = code_blocks::split(html);
            let dark = theme.is_dark();
            v_flex()
                .gap_1()
                .text_sm()
                .text_color(theme.foreground)
                .children(segments.into_iter().enumerate().map(|(i, segment)| {
                    let id = ElementId::Name(format!("msg-{}-{i}", row.id.0).into());
                    match segment {
                        code_blocks::Segment::Html(html) => message_text(
                            TextView::html(id, SharedString::from(html)),
                            dark,
                            open_profile.clone(),
                        ),
                        code_blocks::Segment::Code { lang, code } => message_text(
                            TextView::markdown(
                                id,
                                SharedString::from(code_blocks::fenced(lang.as_deref(), &code)),
                            ),
                            dark,
                            open_profile.clone(),
                        ),
                    }
                }))
                .into_any_element()
        }
        Body::Text(text) => div()
            .text_sm()
            .text_color(theme.foreground)
            .child(text.clone())
            .into_any_element(),
        Body::Deleted => div()
            .text_sm()
            .italic()
            .text_color(theme.muted_foreground)
            .child("This message was deleted")
            .into_any_element(),
        Body::Event(text) => h_flex()
            .gap_1p5()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(Icon::new(IconName::Info).xsmall())
            .child(text.clone())
            .into_any_element(),
        Body::Meeting(meeting) => meeting_card(meeting, &row.id, meetings, cx),
    };

    let footer = h_flex()
        .gap_3()
        .text_xs()
        .text_color(theme.muted_foreground)
        .when(row.edited, |el| el.child("(edited)"))
        .when(!row.reactions.is_empty(), |el| {
            el.child(
                h_flex()
                    .gap_1()
                    .children(row.reactions.iter().enumerate().map(|(i, r)| {
                        let on_react = reacting
                            .as_ref()
                            .filter(|_| !row.pending)
                            .map(|reacting| reacting.on_react.clone());
                        let (id, key, emoji, mine) =
                            (row.id.clone(), r.key.clone(), r.emoji.clone(), r.mine);
                        h_flex()
                            .id(SharedString::from(format!("reaction-{index}-{i}")))
                            .gap_1()
                            .px_1p5()
                            .rounded_full()
                            .border_1()
                            .when(mine, |el| {
                                el.border_color(theme.primary)
                                    .bg(theme.primary.opacity(0.12))
                                    .text_color(theme.foreground)
                            })
                            .when(!mine, |el| el.border_color(theme.border))
                            .child(r.emoji.clone())
                            .child(r.count.to_string())
                            .when_some(on_react, |el, on_react| {
                                el.cursor_pointer()
                                    .hover(|s| s.border_color(theme.primary))
                                    .on_click(move |_, window, cx| {
                                        on_react(
                                            id.clone(),
                                            key.clone(),
                                            emoji.clone(),
                                            !mine,
                                            window,
                                            cx,
                                        )
                                    })
                            })
                    })),
            )
        })
        // A pending post has no id Teams knows, so it can't be replied to yet.
        .when_some(
            on_thread.clone().filter(|_| !row.pending),
            |el, on_thread| {
                let label: SharedString = match row.replies.len() {
                    0 => "Reply in thread".into(),
                    1 => "1 reply".into(),
                    n => format!("{n} replies").into(),
                };
                let id = row.id.clone();
                el.child(
                    div()
                        .id(("thread-link", index))
                        .cursor_pointer()
                        .text_color(if !row.replies.is_empty() {
                            theme.link
                        } else {
                            theme.muted_foreground
                        })
                        .hover(|s| s.underline())
                        .child(label)
                        .on_click(move |_, window, cx| on_thread(id.clone(), window, cx)),
                )
            },
        );

    let content = v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .when(row.pending, |el| el.opacity(0.55))
        .child(body)
        .children(render_images(
            row,
            images,
            gif_toggles,
            open_image_viewer,
            cx,
        ))
        .child(footer);

    let show_toolbar =
        !row.pending && !matches!(row.body, Body::Deleted | Body::Event(_) | Body::Meeting(_));
    let is_mine = me_id.is_some_and(|me| row.author_id.as_deref() == Some(me));

    let toolbar = show_toolbar.then(|| {
        let plain_text = match &row.body {
            Body::Html(html) => strip_tags(html),
            Body::Text(text) => text.clone(),
            _ => String::new(),
        };
        let copy_text = plain_text.clone();
        let picking_here = reacting
            .as_ref()
            .is_some_and(|r| r.picking.as_ref() == Some(&row.id));
        let more_reactions = reacting.as_ref().and_then(|reacting| {
            let picker = reacting.picker.clone()?;
            let picker_focus = picker.focus_handle(cx);
            let on_pick = reacting.on_pick.clone();
            let id = row.id.clone();
            Popover::new(("more-reactions", index))
                .anchor(Anchor::TopRight)
                .open(picking_here)
                .on_open_change(move |open, window, cx| {
                    on_pick(open.then(|| id.clone()), window, cx)
                })
                .track_focus(&picker_focus)
                .trigger(
                    Button::new(("more-reactions-button", index))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(IconName::Plus))
                        .tooltip("More reactions"),
                )
                .content(move |_, _, _| picker.clone())
                .into()
        });
        let mut bar = h_flex()
            .id(("toolbar", index))
            .absolute()
            .top_0()
            .right_4()
            .mt(px(-4.))
            .px_0p5()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .shadow_sm()
            .opacity(if picking_here { 1. } else { 0. })
            .group_hover("msg", |s| s.opacity(1.))
            .children(reacting.iter().flat_map(|reacting| {
                reacting.quick.iter().enumerate().map(|(i, quick)| {
                    let on_react = reacting.on_react.clone();
                    let id = row.id.clone();
                    let mine = row.reactions.iter().any(|r| r.key == quick.key && r.mine);
                    Button::new(SharedString::from(format!("quick-{index}-{i}")))
                        .xsmall()
                        .ghost()
                        .label(quick.emoji)
                        .selected(mine)
                        .tooltip(if mine { "Remove reaction" } else { "React" })
                        .on_click(move |_, window, cx| {
                            on_react(
                                id.clone(),
                                quick.key.to_string(),
                                quick.emoji.to_string(),
                                !mine,
                                window,
                                cx,
                            )
                        })
                })
            }))
            .children(more_reactions)
            .child(
                Button::new(("copy", index))
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(IconName::Copy))
                    .tooltip("Copy text")
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                    }),
            );
        if let Some(on_thread) = on_thread.clone().filter(|_| !row.pending) {
            let id = row.id.clone();
            bar = bar.child(
                Button::new(("thread", index))
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(gpui_kit::assets::IconName::CornerUpLeft))
                    .tooltip("Reply in thread")
                    .on_click(move |_, window, cx| on_thread(id.clone(), window, cx)),
            );
        }
        if is_mine {
            if let Some(on_edit) = on_edit {
                let id = row.id.clone();
                bar = bar.child(
                    Button::new(("edit", index))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(gpui_kit::assets::IconName::Pen))
                        .tooltip("Edit message")
                        .on_click(move |_, window, cx| {
                            on_edit(id.clone(), plain_text.clone(), window, cx)
                        }),
                );
            }
            if let Some(on_delete) = on_delete {
                let id = row.id.clone();
                bar = bar.child(
                    Button::new(("delete", index))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(gpui_kit::assets::IconName::Trash))
                        .tooltip("Delete message")
                        .on_click(move |_, window, cx| on_delete(id.clone(), window, cx)),
                );
            }
        }
        bar
    });

    if continues {
        return div()
            .id(("row", index))
            .group("msg")
            .relative()
            .w_full()
            .pl(px(60.))
            .pr_4()
            .py_0p5()
            .hover(|s| s.bg(theme.muted))
            .when(row.mentions_me, |el| mentioned(el, cx))
            .child(content)
            .children(toolbar)
            .into_any_element();
    }

    h_flex()
        .id(("row", index))
        .group("msg")
        .relative()
        .w_full()
        .items_start()
        .gap_3()
        .px_4()
        .pt_3()
        .pb_0p5()
        .hover(|s| s.bg(theme.muted))
        .when(row.mentions_me, |el| mentioned(el, cx))
        .child(avatars.get(&row.author).map_or_else(
            || {
                div()
                    .flex_none()
                    .size(px(32.))
                    .rounded_md()
                    .bg(avatar_color(&row.author))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(white())
                    .child(initials(&row.author))
                    .into_any_element()
            },
            |avatar| {
                Avatar::new()
                    .src(avatar.clone())
                    .name(row.author.clone())
                    .small()
                    .into_any_element()
            },
        ))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    h_flex()
                        .gap_2()
                        .items_baseline()
                        .child(
                            div()
                                .id(("author-link", index))
                                .cursor_pointer()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .child(row.author.clone())
                                .when_some(row.author_id.clone(), |el, author_id| {
                                    let open_profile = open_profile.clone();
                                    el.on_click(move |_, window, cx| {
                                        open_profile(author_id.clone(), window, cx)
                                    })
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(row.time_label()),
                        ),
                )
                .child(content),
        )
        .children(toolbar)
        .into_any_element()
}

impl Snak {
    fn render_login(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let prompt = match &self.screen {
            Screen::Login { prompt } => prompt.clone(),
            _ => None,
        };
        let service = self.connector.service_name().to_string();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(theme.background)
            .child(div().text_3xl().font_weight(FontWeight::BOLD).child("Snak"))
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(format!("Sign in to {service}")),
            )
            .map(|el| match prompt {
                None if self.error.is_some() => el,
                None => el.child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Getting a sign-in code…"),
                ),
                Some(prompt) => {
                    let url = prompt.url.clone();
                    let user_code = prompt.code.clone();
                    el.child(
                        div()
                            .text_3xl()
                            .font_family("Menlo")
                            .font_weight(FontWeight::BOLD)
                            .child(prompt.code.clone()),
                    )
                    .child(
                        Button::new("open-login")
                            .primary()
                            .label("Copy code and open sign-in page")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(user_code.clone()));
                                cx.open_url(&url);
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Or go to {} and enter the code.", prompt.url)),
                    )
                }
            })
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .max_w(px(560.))
                                .text_sm()
                                .text_color(theme.danger)
                                .child(error),
                        )
                        .child(
                            Button::new("retry")
                                .label("Try again")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.error = None;
                                    this.restore(cx);
                                })),
                        ),
                )
            })
    }

    fn render_sidebar_entry(
        &self,
        entry: &Conversation,
        ix: usize,
        depth: usize,
        show_group: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let key = entry.id.0.clone();
        let active = !self.showing_unreads
            && !self.showing_threads
            && !self.showing_timeline
            && self.selected.as_ref() == Some(&entry.id);
        let muted = self.is_muted(entry);
        let hidden = self.prefs.hidden.contains(&key);
        let off_timeline = self.prefs.timeline_excluded.contains(&key);
        // Muted entries never shout; that is the point of muting.
        let unread = entry.unread && !muted;
        let unread_count = self
            .unread_counts
            .get(&entry.id)
            .and_then(|known| known.count);
        // Presence dots only make sense on a DM: a group has no one status.
        let presence_dot = if matches!(entry.kind, ConversationKind::Direct) {
            self.presences
                .get(&entry.title)
                .map(|presence| Self::presence_color(presence.availability.as_str(), theme))
        } else {
            None
        };
        let prefix = if entry.is_channel() {
            div().child("#").into_any_element()
        } else if matches!(entry.kind, snak_chat::ConversationKind::Group) {
            Icon::new(gpui_kit::assets::IconName::Users)
                .xsmall()
                .into_any_element()
        } else if let Some(avatar) = self.avatars.get(&entry.title) {
            Avatar::new()
                .src(avatar.clone())
                .name(entry.title.clone())
                .xsmall()
                .into_any_element()
        } else {
            Icon::new(IconName::User).xsmall().into_any_element()
        };
        let clicked = entry.id.clone();
        let view = cx.entity();
        let placement = self.prefs.placement(&key);
        let sections: Vec<(usize, String)> = self
            .prefs
            .sections
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.name.clone()))
            .collect();

        h_flex()
            .id(("entry", ix))
            .w_full()
            .gap_1p5()
            .pl(px(8. + 12. * depth.saturating_sub(1) as f32))
            .pr_2()
            .py(px(3.))
            .rounded_md()
            .cursor_pointer()
            .text_sm()
            .map(|el| {
                if active {
                    el.bg(theme.sidebar_primary)
                        .text_color(theme.sidebar_primary_foreground)
                } else {
                    el.text_color(if unread {
                        theme.sidebar_foreground
                    } else {
                        theme.muted_foreground
                    })
                    .hover(|s| s.bg(theme.sidebar_accent))
                }
            })
            .when(muted || hidden, |el| el.opacity(0.55))
            .when(unread, |el| el.font_weight(FontWeight::BOLD))
            .when_some(presence_dot, |el, dot| {
                el.child(div().flex_none().size(px(7.)).rounded_full().bg(dot))
            })
            .child(div().flex_none().w(px(12.)).child(prefix))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(entry.title.clone()),
            )
            .when_some(
                entry.group().filter(|_| show_group).map(|g| g.name.clone()),
                |el, detail| {
                    el.child(
                        div()
                            .flex_none()
                            .max_w(px(96.))
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::NORMAL)
                            .text_color(if active {
                                theme.sidebar_primary_foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(detail),
                    )
                },
            )
            .when(unread && !active && Settings::get(cx).unread_dot, |el| {
                el.child(match unread_count {
                    Some(count) => div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(16.))
                        .min_w(px(16.))
                        .px(px(5.))
                        .rounded_full()
                        .bg(theme.primary)
                        .text_color(theme.primary_foreground)
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(unread_badge(count)),
                    None => div()
                        .flex_none()
                        .size(px(7.))
                        .rounded_full()
                        .bg(theme.primary),
                })
            })
            .on_click(
                cx.listener(move |this, _, window, cx| this.select(clicked.clone(), window, cx)),
            )
            .context_menu(move |menu, window, _| {
                let item = |label: String, key: &str, f: fn(&mut Prefs, &str)| {
                    let key = key.to_string();
                    PopupMenuItem::new(label).on_click(
                        window.listener_for(&view, move |this, _, _, cx| {
                            this.update_prefs(cx, |p| f(p, &key))
                        }),
                    )
                };
                let mut menu = menu
                    .item(item(
                        if placement == Placement::Starred {
                            "Unstar"
                        } else {
                            "Star"
                        }
                        .into(),
                        &key,
                        Prefs::toggle_star,
                    ))
                    .item(item(
                        if muted { "Unmute" } else { "Mute" }.into(),
                        &key,
                        Prefs::toggle_muted,
                    ))
                    .item(item(
                        if hidden {
                            "Show in sidebar"
                        } else {
                            "Hide from sidebar"
                        }
                        .into(),
                        &key,
                        Prefs::toggle_hidden,
                    ))
                    .item(item(
                        if off_timeline {
                            "Show in timeline"
                        } else {
                            "Hide from timeline"
                        }
                        .into(),
                        &key,
                        Prefs::toggle_timeline_excluded,
                    ))
                    .separator();
                for (i, name) in &sections {
                    if placement == Placement::Section(*i) {
                        continue;
                    }
                    let (i, key) = (*i, key.clone());
                    menu = menu.item(PopupMenuItem::new(format!("Move to {name}")).on_click(
                        window.listener_for(&view, move |this, _, _, cx| {
                            this.update_prefs(cx, |p| p.move_to_section(&key, i))
                        }),
                    ));
                }
                if matches!(placement, Placement::Section(_)) {
                    menu = menu.item(item(
                        "Remove from section".into(),
                        &key,
                        Prefs::remove_from_section,
                    ));
                }
                let key = key.clone();
                menu.item(
                    PopupMenuItem::new("New section…").on_click(window.listener_for(
                        &view,
                        move |this, _, window, cx| {
                            this.new_section_dialog(Some(key.clone()), window, cx)
                        },
                    )),
                )
            })
    }

    /// The sidebar as display rows, shared by rendering and Option+arrow navigation.
    // One pass in display order on purpose: split up, the rules for which
    // section a row lands in would be spread over several functions.
    // skipcq: RS-R1000
    fn sidebar_rows(&self, query: &str, cx: &App) -> Vec<SidebarRow> {
        let settings = Settings::get(cx);
        let dm_limit = settings.dm_limit.max(1.) as usize;
        let team_names = settings.show_team_names;
        let searching = !query.is_empty();
        let prefs = &self.prefs;
        let is_selected = |c: &Conversation| self.selected.as_ref() == Some(&c.id);
        let visible = |c: &&Conversation| {
            let key = c.id.0.as_str();
            sidebar::matches(c, query)
                // Search reaches everything, including what you hid.
                && (searching || self.show_hidden || !prefs.hidden.contains(key))
                && (searching || !prefs.unreads_only || is_selected(c)
                    || (c.unread && !self.is_muted(c)))
        };
        // A collapsed group still shows what needs attention, as Slack does.
        let shown_when_collapsed =
            |c: &Conversation| is_selected(c) || (c.unread && !self.is_muted(c));
        let collapsed = |key: &str| {
            !searching
                && if key == "service-hidden" {
                    !prefs.collapsed.contains(key)
                } else {
                    prefs.collapsed.contains(key)
                }
        };
        let filtering = searching || prefs.unreads_only;

        let all: Vec<&Conversation> = self.conversations.iter().filter(visible).collect();
        let placed = |placement: Placement| {
            all.iter()
                .copied()
                .filter(move |c| prefs.placement(&c.id.0) == placement)
        };
        let team_channels = |team_id: &str| -> Vec<&Conversation> {
            let mut channels: Vec<&Conversation> = placed(Placement::Default)
                .filter(|c| c.group().is_some_and(|g| g.id == team_id))
                .collect();
            channels.sort_by_key(|c| (c.title != "general", c.title.to_lowercase()));
            channels
        };

        let mut teams: Vec<Group> = Vec::new();
        for group in self.conversations.iter().filter_map(Conversation::group) {
            if !teams.iter().any(|t| t.id == group.id) {
                teams.push(group.clone());
            }
        }
        teams.sort_by_key(|t| t.name.to_lowercase());

        let mut rows = Vec::new();
        let push_group = |rows: &mut Vec<SidebarRow>,
                          header: Header,
                          items: Vec<&Conversation>,
                          show_group: bool,
                          always_show_header: bool| {
            let is_collapsed = collapsed(&header.key);
            let depth = header.depth + 1;
            let items: Vec<SidebarRow> = items
                .into_iter()
                .filter(|c| !is_collapsed || shown_when_collapsed(c))
                .map(|c| SidebarRow::Item {
                    conversation: c.clone(),
                    depth,
                    show_group: show_group && team_names,
                })
                .collect();
            // A collapsed header normally stays so it can be reopened, but when
            // filtering, an empty group is noise whether collapsed or not.
            if items.is_empty() && !always_show_header && (!is_collapsed || filtering) {
                return;
            }
            rows.push(SidebarRow::Header(Header {
                collapsed: is_collapsed,
                ..header
            }));
            rows.extend(items);
        };

        push_group(
            &mut rows,
            Header::new("starred", "Starred", 0),
            placed(Placement::Starred).collect(),
            true,
            false,
        );

        let filing = !searching && !prefs.unreads_only;
        for (i, section) in prefs.sections.iter().enumerate() {
            let mut header = Header::new(&group_key("section", &section.name), &section.name, 0);
            header.section = Some(i);
            let loose: Vec<&Conversation> = placed(Placement::Section(i)).collect();
            // Built apart so the section header can be kept whenever anything
            // inside it shows, including a team below it.
            let mut section_rows = Vec::new();
            push_group(&mut section_rows, header.clone(), loose, true, true);
            let section_collapsed = collapsed(&header.key);
            for team in teams
                .iter()
                .filter(|t| prefs.placement(&team_key(&t.id)) == Placement::Section(i))
            {
                let channels = team_channels(&team.id);
                if section_collapsed {
                    section_rows.extend(
                        channels
                            .into_iter()
                            .filter(|c| shown_when_collapsed(c))
                            .map(|c| SidebarRow::Item {
                                conversation: c.clone(),
                                depth: 1,
                                show_group: team_names,
                            }),
                    );
                    continue;
                }
                let mut team_header = Header::new(&team_key(&team.id), &team.name, 1);
                team_header.team = Some(team.id.clone());
                push_group(&mut section_rows, team_header, channels, false, false);
            }
            let only_header = section_rows.len() == 1;
            if !only_header || filing || (section_collapsed && !filtering) {
                rows.extend(section_rows);
            }
        }

        for team in teams
            .iter()
            .filter(|t| prefs.placement(&team_key(&t.id)) == Placement::Default)
        {
            let mut header = Header::new(&team_key(&team.id), &team.name, 0);
            header.team = Some(team.id.clone());
            push_group(&mut rows, header, team_channels(&team.id), false, false);
        }

        let mut dms: Vec<&Conversation> = placed(Placement::Default)
            .filter(|c| !c.is_channel() && !c.service_hidden)
            .collect();
        dms.sort_by_key(|c| std::cmp::Reverse(c.last_activity));
        dms.truncate(if searching { usize::MAX } else { dm_limit });
        push_group(
            &mut rows,
            Header::new("dms", "Direct messages", 0),
            dms,
            false,
            true,
        );

        let mut hidden: Vec<&Conversation> =
            all.iter().copied().filter(|c| c.service_hidden).collect();
        hidden.sort_by_key(|c| std::cmp::Reverse(c.last_activity));
        push_group(
            &mut rows,
            Header::new("service-hidden", "Hidden chats", 0),
            hidden,
            false,
            false,
        );
        rows
    }

    fn step_conversation(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.query(cx);
        let order: Vec<ConversationId> = self
            .sidebar_rows(&query, cx)
            .into_iter()
            .filter_map(|row| match row {
                SidebarRow::Item { conversation, .. } => Some(conversation.id),
                SidebarRow::Header(_) => None,
            })
            .collect();
        if order.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .filter(|_| !self.showing_unreads)
            .and_then(|s| order.iter().position(|id| id == s));
        let next = match current {
            Some(i) => (i as isize + delta).clamp(0, order.len() as isize - 1) as usize,
            None if delta > 0 => 0,
            None => order.len() - 1,
        };
        self.select(order[next].clone(), window, cx);
    }

    fn render_sidebar_header(
        &self,
        header: &Header,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let key = header.key.clone();
        let view = cx.entity();
        let team = header.team.clone();
        let section = header.section;
        let team_placement = team.as_deref().map(|t| self.prefs.placement(&team_key(t)));
        let team_off_timeline = team
            .as_deref()
            .is_some_and(|t| self.prefs.timeline_excluded.contains(&team_key(t)));
        let sections: Vec<(usize, String)> = self
            .prefs
            .sections
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.name.clone()))
            .collect();

        h_flex()
            .id(("group", ix))
            .w_full()
            .gap_1()
            .pl(px(8. + 12. * header.depth as f32))
            .pr_2()
            .pt(if header.depth == 0 { px(14.) } else { px(6.) })
            .pb_1()
            .cursor_pointer()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .hover(|s| s.text_color(theme.sidebar_foreground))
            .child(div().min_w_0().truncate().child(header.label.clone()))
            .child(
                div().flex_none().child(
                    Icon::new(if header.collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .xsmall(),
                ),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_prefs(cx, |p| p.toggle_collapsed(&key))
            }))
            .context_menu(move |menu, window, _| {
                if let Some(i) = section {
                    return menu.item(PopupMenuItem::new("Delete section").on_click(
                        window.listener_for(&view, move |this, _, _, cx| {
                            this.update_prefs(cx, |p| p.delete_section(i))
                        }),
                    ));
                }
                let Some(team) = team.clone() else {
                    return menu;
                };
                let key = team_key(&team);
                let mut menu = {
                    let key = key.clone();
                    menu.item(
                        PopupMenuItem::new(if team_off_timeline {
                            "Show team in timeline"
                        } else {
                            "Hide team from timeline"
                        })
                        .on_click(window.listener_for(
                            &view,
                            move |this, _, _, cx| {
                                this.update_prefs(cx, |p| p.toggle_timeline_excluded(&key))
                            },
                        )),
                    )
                    .separator()
                };
                for (i, name) in &sections {
                    if team_placement == Some(Placement::Section(*i)) {
                        continue;
                    }
                    let (i, key) = (*i, key.clone());
                    menu = menu.item(PopupMenuItem::new(format!("Move team to {name}")).on_click(
                        window.listener_for(&view, move |this, _, _, cx| {
                            this.update_prefs(cx, |p| p.move_to_section(&key, i))
                        }),
                    ));
                }
                if matches!(team_placement, Some(Placement::Section(_))) {
                    let key = key.clone();
                    menu = menu.item(PopupMenuItem::new("Remove team from section").on_click(
                        window.listener_for(&view, move |this, _, _, cx| {
                            this.update_prefs(cx, |p| p.remove_from_section(&key))
                        }),
                    ));
                }
                menu.item(PopupMenuItem::new("Move team to new section…").on_click(
                    window.listener_for(&view, move |this, _, window, cx| {
                        this.new_section_dialog(Some(key.clone()), window, cx)
                    }),
                ))
            })
    }

    /// The "Upcoming" block: the next few meetings with a way to join.
    /// Nothing at all when there are none, so a service without a calendar
    /// shows no empty header.
    fn render_upcoming(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let now = chrono::Utc::now();
        let meetings = upcoming(&self.meetings, now);
        if meetings.is_empty() {
            return None;
        }
        let collapsed = self.prefs.collapsed.contains(UPCOMING_KEY);
        let header = Header {
            collapsed,
            ..Header::new(UPCOMING_KEY, "Upcoming", 0)
        };
        let header = self
            .render_sidebar_header(&header, usize::MAX, cx)
            .into_any_element();
        let service = self.service_name();
        let theme = cx.theme();
        let rows = meetings.into_iter().enumerate().map(|(i, meeting)| {
            let live = meeting.is_live(now);
            let start = meeting.starts_at.with_timezone(&chrono::Local);
            let when = if live {
                "Now".to_string()
            } else if start.date_naive() == now.with_timezone(&chrono::Local).date_naive() {
                start.format("%H:%M").to_string()
            } else {
                start.format("%a %H:%M").to_string()
            };
            let join = meeting.safe_join_url().map(str::to_string);
            h_flex()
                .id(("upcoming", i))
                .px_2()
                .py(px(2.))
                .gap_2()
                .rounded_md()
                .text_sm()
                .text_color(theme.sidebar_foreground)
                .hover(|s| s.bg(theme.sidebar_accent))
                .child(
                    div()
                        .flex_none()
                        .w(px(56.))
                        .text_xs()
                        .map(|el| {
                            if live {
                                el.font_weight(FontWeight::BOLD).text_color(theme.success)
                            } else {
                                el.text_color(theme.muted_foreground)
                            }
                        })
                        .child(when),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(meeting.display_title().to_string()),
                )
                .when_some(join, |el, url| {
                    el.child(
                        Button::new(("upcoming-join", i))
                            .xsmall()
                            .ghost()
                            .label("Join")
                            .tooltip(format!("Join in {service}"))
                            .on_click(move |_, _, cx| open_join_url(&url, cx)),
                    )
                })
        });
        Some(
            v_flex()
                .child(header)
                .when(!collapsed, |el| el.children(rows))
                .into_any_element(),
        )
    }

    fn meeting_context(&self) -> MeetingContext {
        MeetingContext {
            service: self.service_name().into(),
            calendar: self.meetings.clone(),
        }
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.query(cx);
        let rows = self.sidebar_rows(&query, cx);
        let hidden_count = self
            .conversations
            .iter()
            .filter(|c| self.prefs.hidden.contains(&c.id.0))
            .count();

        let unread_count = self.unread_entries().len();
        let theme = cx.theme();
        let mut list = v_flex()
            .px_2()
            .pb_4()
            .child(
                h_flex()
                    .id("all-unreads")
                    .mt_1()
                    .px_2()
                    .py(px(3.))
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .map(|el| {
                        if self.showing_unreads {
                            el.bg(theme.sidebar_primary)
                                .text_color(theme.sidebar_primary_foreground)
                        } else {
                            el.text_color(theme.sidebar_foreground)
                                .hover(|s| s.bg(theme.sidebar_accent))
                        }
                    })
                    .child(div().flex_1().child("All unreads"))
                    .when(unread_count > 0, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .child(unread_count.to_string()),
                        )
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.show_unreads(window, cx))),
            )
            .child(
                h_flex()
                    .id("threads-view")
                    .px_2()
                    .py(px(3.))
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .map(|el| {
                        if self.showing_threads {
                            el.bg(theme.sidebar_primary)
                                .text_color(theme.sidebar_primary_foreground)
                        } else {
                            el.text_color(theme.sidebar_foreground)
                                .hover(|s| s.bg(theme.sidebar_accent))
                        }
                    })
                    .child(div().flex_1().child("Threads"))
                    .when(!self.my_threads.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .child(self.my_threads.len().to_string()),
                        )
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_threads(&ShowThreads, window, cx)
                    })),
            )
            .child(
                h_flex()
                    .id("timeline-view")
                    .px_2()
                    .py(px(3.))
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .map(|el| {
                        if self.showing_timeline {
                            el.bg(theme.sidebar_primary)
                                .text_color(theme.sidebar_primary_foreground)
                        } else {
                            el.text_color(theme.sidebar_foreground)
                                .hover(|s| s.bg(theme.sidebar_accent))
                        }
                    })
                    .child(div().flex_1().child("Timeline"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_timeline(&ShowTimeline, window, cx)
                    })),
            )
            .children(self.render_upcoming(cx));
        for (ix, row) in rows.iter().enumerate() {
            list = match row {
                SidebarRow::Header(header) => {
                    list.child(self.render_sidebar_header(header, ix, cx))
                }
                SidebarRow::Item {
                    conversation,
                    depth,
                    show_group,
                } => {
                    list.child(self.render_sidebar_entry(conversation, ix, *depth, *show_group, cx))
                }
            };
        }

        let theme = cx.theme();
        let unreads_only = self.prefs.unreads_only;
        v_flex()
            .flex_none()
            .w(px(self.sidebar_width()))
            .h_full()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                h_flex()
                    .px_4()
                    .pt_3()
                    .pb_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.muted_foreground)
                            .child("Conversations"),
                    )
                    .child(
                        Button::new("unreads-only")
                            .xsmall()
                            .map(|b| if unreads_only { b.primary() } else { b.ghost() })
                            .label("Unreads")
                            .tooltip("Show only unread conversations")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_prefs(cx, |p| p.unreads_only = !p.unreads_only)
                            })),
                    ),
            )
            .child(div().px_3().pb_2().child(Input::new(&self.jump).small()))
            .child(
                div()
                    .id("sidebar-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
            .when(hidden_count > 0, |el| {
                let label = if self.show_hidden {
                    format!("Hide {hidden_count} hidden")
                } else {
                    format!("{hidden_count} hidden · Show")
                };
                el.child(
                    div()
                        .id("toggle-hidden")
                        .px_4()
                        .py_2()
                        .text_xs()
                        .cursor_pointer()
                        .text_color(theme.muted_foreground)
                        .hover(|s| s.text_color(theme.sidebar_foreground))
                        .child(label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_hidden = !this.show_hidden;
                            cx.notify();
                        })),
                )
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_timeline(
        id: &'static str,
        scroller: &Entity<MessageScrollerState>,
        rows: Rc<Vec<Message>>,
        on_thread: Option<OnThread>,
        on_edit: Option<OnEdit>,
        on_delete: Option<OnDelete>,
        reacting: Option<Reacting>,
        me_id: Option<String>,
        open_profile: OpenProfile,
        images: ImageCache,
        gif_toggles: GifToggles,
        top_seen: Option<TopSeen>,
        avatars: HashMap<String, Arc<Image>>,
        open_image_viewer: OpenImageViewer,
        meetings: MeetingContext,
    ) -> impl IntoElement {
        MessageScroller::new(id, scroller.clone(), move |index, _, cx| {
            // A row 0 on screen is the top of what's loaded; only the main
            // timeline carries one, the thread panel pages nothing.
            if let Some(top_seen) = top_seen.as_ref()
                && index == 0
            {
                top_seen.set(true);
            }
            let Some(row) = rows.get(index) else {
                return div().into_any_element();
            };
            let previous = index.checked_sub(1).and_then(|i| rows.get(i));
            render_row(
                row,
                previous,
                on_thread.clone(),
                on_edit.clone(),
                on_delete.clone(),
                reacting.clone(),
                me_id.as_deref(),
                open_profile.clone(),
                index,
                &images,
                &gif_toggles,
                &avatars,
                open_image_viewer.clone(),
                &meetings,
                cx,
            )
        })
        // The scroller puts 2rem under every row, for chat bubbles; rows here
        // carry their own top padding, Slack style, so the extra gap goes.
        .with_row_style({
            let mut style = StyleRefinement::default();
            style.padding.bottom = Some(px(0.).into());
            style
        })
    }

    fn unread_entries(&self) -> Vec<Conversation> {
        let mut unread: Vec<Conversation> = self
            .conversations
            .iter()
            .filter(|e| {
                let key = e.id.0.as_str();
                e.unread && !self.is_muted(e) && !self.prefs.hidden.contains(key)
            })
            .cloned()
            .collect();
        unread.sort_by_key(|e| std::cmp::Reverse(e.last_activity));
        unread
    }

    fn render_unreads(&self, cx: &mut Context<Self>) -> AnyElement {
        let unread = self.unread_entries();
        let theme = cx.theme();
        let mut list = v_flex().gap_1().p_4();
        if unread.is_empty() {
            list = list.child(
                div()
                    .pt_16()
                    .w_full()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child("You're all caught up."),
            );
        }
        for (i, entry) in unread.into_iter().enumerate() {
            let title: SharedString = if entry.is_channel() {
                format!("# {}", entry.title).into()
            } else {
                entry.title.clone().into()
            };
            let clicked = entry.id.clone();
            list = list.child(
                v_flex()
                    .id(("unread", i))
                    .w_full()
                    .gap_1()
                    .px_4()
                    .py_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.muted))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().font_weight(FontWeight::BOLD).child(title))
                            .when_some(entry.group().map(|g| g.name.clone()), |el, team| {
                                el.child(
                                    div()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child(team),
                                )
                            }),
                    )
                    .when_some(entry.preview.clone(), |el, preview| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .line_clamp(2)
                                .child(preview),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(clicked.clone(), window, cx)
                    })),
            );
        }
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(48.))
                    .px_4()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_weight(FontWeight::BOLD).child("All unreads")),
            )
            .child(
                div()
                    .id("unreads")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
            .into_any_element()
    }

    fn render_threads(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut list = v_flex().gap_1().p_4();
        if self.my_threads.is_empty() {
            list = list.child(
                div()
                    .pt_16()
                    .w_full()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child("No threads yet. Open a channel to see threads you posted in."),
            );
        }
        for (i, entry) in self.my_threads.iter().enumerate() {
            let channel: SharedString = format!("# {}", entry.channel_title).into();
            let conversation = entry.conversation.clone();
            let root_id = entry.root_id.clone();
            let replies: SharedString = match entry.reply_count {
                1 => "1 reply".into(),
                n => format!("{n} replies").into(),
            };
            list = list.child(
                v_flex()
                    .id(("thread-entry", i))
                    .w_full()
                    .gap_1()
                    .px_4()
                    .py_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.muted))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(channel),
                            )
                            .when_some(entry.team_name.clone(), |el, team| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(team),
                                )
                            }),
                    )
                    .child(
                        h_flex().gap_2().child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .text_sm()
                                .child(entry.author.clone()),
                        ),
                    )
                    .when(!entry.preview.is_empty(), |el| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .line_clamp(2)
                                .child(entry.preview.clone()),
                        )
                    })
                    .child(div().text_xs().text_color(theme.link).child(replies))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(conversation.clone(), window, cx);
                        this.open_thread(root_id.clone(), window, cx);
                    })),
            );
        }
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(48.))
                    .px_4()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_weight(FontWeight::BOLD).child("Threads")),
            )
            .child(
                div()
                    .id("threads-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
            .into_any_element()
    }

    fn render_timeline_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let body = if self.timeline_rows.is_empty() {
            div()
                .pt_16()
                .w_full()
                .text_center()
                .text_color(theme.muted_foreground)
                .child(if self.timeline_loading {
                    "Loading timeline…"
                } else {
                    "Nothing in the timeline yet"
                })
                .into_any_element()
        } else {
            let rows = self.timeline_rows.clone();
            let view = cx.entity().downgrade();
            let list = list(self.timeline_list.clone(), move |index, _, cx| {
                div()
                    .px_3()
                    .child(match rows.get(index) {
                        Some(row) => render_timeline_row(row, index, view.clone(), cx),
                        None => div().into_any_element(),
                    })
                    .into_any_element()
            })
            .size_full();
            let top = self.timeline_list.logical_scroll_top();
            self.timeline_drawn_top.set(top.item_ix);
            let heading_in_view = top.offset_in_item <= px(0.)
                && matches!(
                    self.timeline_rows.get(top.item_ix),
                    Some(timeline::Row::Day(_))
                );
            let sticky = (!heading_in_view)
                .then(|| timeline::day_of_row(&self.timeline_rows, top.item_ix))
                .flatten();
            div()
                .relative()
                .size_full()
                .child(list)
                .child({
                    let state = self.timeline_list.clone();
                    let drawn = self.timeline_drawn_top.clone();
                    let checked = self.timeline_checked_top.clone();
                    let view = cx.entity().downgrade();
                    canvas(
                        move |_, _, cx| {
                            let top = state.logical_scroll_top().item_ix;
                            let redraw = drawn.get() != top;
                            let recheck = checked.replace(top) != top;
                            if redraw || recheck {
                                cx.defer(move |cx| {
                                    view.update(cx, |this, cx| {
                                        if recheck {
                                            this.check_timeline_older(cx);
                                        }
                                        if redraw {
                                            cx.notify();
                                        }
                                    })
                                    .ok();
                                });
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full()
                })
                .vertical_scrollbar(&self.timeline_list)
                .when_some(sticky, |el, day| {
                    el.child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .px_3()
                            .py_1()
                            .bg(theme.background)
                            .border_b_1()
                            .border_color(theme.border)
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.muted_foreground)
                            .child(timeline_day_label(day)),
                    )
                })
                .into_any_element()
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(48.))
                    .px_4()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_weight(FontWeight::BOLD).child("Timeline"))
                    .when(
                        self.timeline_older_task.is_some()
                            || (self.timeline_loading && !self.timeline_rows.is_empty()),
                        |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Loading…"),
                            )
                        },
                    )
                    .when(self.timeline_list.logical_scroll_top().item_ix > 0, |el| {
                        el.child(
                            Button::new("timeline-newest")
                                .label("Newest")
                                .small()
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.timeline_list.scroll_to(ListOffset {
                                        item_ix: 0,
                                        offset_in_item: px(0.),
                                    });
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        div().ml_auto().w(px(180.)).child(
                            DatePicker::new(&self.timeline_date)
                                .small()
                                .placeholder("Jump to date"),
                        ),
                    ),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_search(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut list = v_flex().gap_1().p_4();
        if self.search_results.is_empty() {
            let hint = if self.search_input.read(cx).value().trim().is_empty() {
                "Type to search messages…"
            } else {
                "No results"
            };
            list = list.child(
                div()
                    .pt_8()
                    .w_full()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child(hint),
            );
        }
        for (i, result) in self.search_results.iter().enumerate() {
            let title = result.conversation_title.clone();
            let clicked = result.conversation.clone();
            list = list.child(
                v_flex()
                    .id(("search-result", i))
                    .w_full()
                    .gap_0p5()
                    .px_4()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.muted))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .child(result.author.clone()),
                            )
                            .when(!title.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(title),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .line_clamp(2)
                            .child(result.snippet.clone()),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.searching = false;
                        this.search_results.clear();
                        this.search_task = None;
                        this.select(clicked.clone(), window, cx);
                    })),
            );
        }
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(48.))
                    .px_4()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_weight(FontWeight::BOLD).child("Search messages"))
                    .child(div().flex_1())
                    .child(
                        Button::new("close-search")
                            .small()
                            .ghost()
                            .label("Close")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_search(window, cx)),
                            ),
                    ),
            )
            .child(div().px_4().py_2().child(Input::new(&self.search_input)))
            .child(
                div()
                    .id("search-results")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
            .into_any_element()
    }

    fn render_conversation(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.searching {
            return self.render_search(cx);
        }
        if self.showing_timeline {
            return self.render_timeline_view(cx);
        }
        if self.showing_threads {
            return self.render_threads(cx);
        }
        let theme = cx.theme();
        let selected = match self.selected_conversation() {
            Some(selected) if !self.showing_unreads => selected,
            _ => return self.render_unreads(cx),
        };
        let is_channel = selected.is_channel();
        let title = selected.title.clone();
        let subtitle = selected.group().map(|g| g.name.clone());
        let can_call = self
            .backend
            .as_ref()
            .is_some_and(|b| b.call_url(&selected.id).is_some());

        let on_thread: Option<OnThread> = is_channel.then(|| {
            let weak = cx.entity().downgrade();
            Rc::new(move |id: MessageId, window: &mut Window, cx: &mut App| {
                weak.update(cx, |this, cx| this.open_thread(id, window, cx))
                    .ok();
            }) as OnThread
        });
        let on_edit: Option<OnEdit> = {
            let weak = cx.entity().downgrade();
            Some(Rc::new(
                move |id: MessageId, text: String, window: &mut Window, cx: &mut App| {
                    weak.update(cx, |this, cx| this.edit_message(id, text, window, cx))
                        .ok();
                },
            ) as OnEdit)
        };
        let on_delete: Option<OnDelete> = {
            let weak = cx.entity().downgrade();
            Some(
                Rc::new(move |id: MessageId, window: &mut Window, cx: &mut App| {
                    weak.update(cx, |this, cx| this.delete_message(id, window, cx))
                        .ok();
                }) as OnDelete,
            )
        };
        let reacting = self.reacting(cx);
        let me_id = self.backend.as_ref().map(|b| b.me().id.clone());
        let open_profile: OpenProfile = {
            let weak = cx.entity().downgrade();
            Arc::new(move |key: String, _: &mut Window, cx: &mut App| {
                weak.update(cx, |this, cx| this.open_profile(key, cx)).ok();
            }) as OpenProfile
        };
        let open_image_viewer: OpenImageViewer = {
            let weak = cx.entity().downgrade();
            Arc::new(
                move |images: Vec<ImageRef>, index: usize, window: &mut Window, cx: &mut App| {
                    weak.update(cx, |this, cx| {
                        this.open_image_viewer(images, index, window, cx)
                    })
                    .ok();
                },
            ) as OpenImageViewer
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(48.))
                    .px_4()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_weight(FontWeight::BOLD).child(if is_channel {
                        format!("# {title}")
                    } else {
                        title
                    }))
                    .when_some(subtitle, |el, sub| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(sub),
                        )
                    })
                    .child(div().flex_1())
                    .when(can_call, |el| {
                        el.child(
                            Button::new("call")
                                .small()
                                .ghost()
                                .label("Call")
                                .on_click(cx.listener(|this, _, _, cx| this.start_call(cx))),
                        )
                    }),
            )
            .child(div().flex_1().min_h_0().child(Self::render_timeline(
                "timeline",
                &self.scroller,
                self.rows.clone(),
                on_thread,
                on_edit,
                on_delete,
                reacting,
                me_id,
                open_profile.clone(),
                self.images.clone(),
                self.gif_toggles.clone(),
                Some(self.top_seen.clone()),
                self.avatars.clone(),
                open_image_viewer.clone(),
                self.meeting_context(),
            )))
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .pb_4()
                    .pt_1()
                    .child(self.composer_mentions.clone()),
            )
            .when_some(self.typing_in(&selected.id), |el, user| {
                // Unknown people still type; they just go without a name.
                let who = if user.is_empty() {
                    "Someone".to_string()
                } else {
                    user
                };
                el.child(
                    div()
                        .flex_none()
                        .pt_0()
                        .px_1()
                        .text_sm()
                        .child(format!("{who} is typing…")),
                )
            })
            .into_any_element()
    }

    fn render_thread(
        &self,
        open_profile: OpenProfile,
        open_image_viewer: OpenImageViewer,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let on_edit: Option<OnEdit> = {
            let weak = cx.entity().downgrade();
            Some(Rc::new(
                move |id: MessageId, text: String, window: &mut Window, cx: &mut App| {
                    weak.update(cx, |this, cx| this.edit_message(id, text, window, cx))
                        .ok();
                },
            ) as OnEdit)
        };
        let on_delete: Option<OnDelete> = {
            let weak = cx.entity().downgrade();
            Some(
                Rc::new(move |id: MessageId, window: &mut Window, cx: &mut App| {
                    weak.update(cx, |this, cx| this.delete_message(id, window, cx))
                        .ok();
                }) as OnDelete,
            )
        };
        let reacting = self.reacting(cx);
        let me_id = self.backend.as_ref().map(|b| b.me().id.clone());
        let thread_w = self.thread_width();
        v_flex()
            .flex_none()
            .w(px(thread_w))
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(48.))
                    .px_4()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_weight(FontWeight::BOLD).child("Thread"))
                    .child(div().flex_1())
                    .child(
                        Button::new("close-thread")
                            .small()
                            .ghost()
                            .label("Close")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_thread(window, cx)),
                            ),
                    ),
            )
            .child(div().flex_1().min_h_0().child(Self::render_timeline(
                "thread",
                &self.thread_scroller,
                self.thread_rows.clone(),
                None,
                on_edit,
                on_delete,
                reacting,
                me_id,
                open_profile.clone(),
                self.images.clone(),
                self.gif_toggles.clone(),
                None,
                self.avatars.clone(),
                open_image_viewer.clone(),
                self.meeting_context(),
            )))
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .pb_4()
                    .pt_1()
                    .child(self.thread_composer_mentions.clone()),
            )
    }

    /// The image viewer, over the whole window; a click anywhere but the
    /// image or its buttons closes it.
    fn render_image_viewer(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        const HEADER: f32 = 48.;
        const MARGIN: f32 = 32.;
        let theme = cx.theme();
        let Some(viewer) = self.image_viewer.as_ref() else {
            return div().into_any_element();
        };
        let Some(image_ref) = viewer.images.get(viewer.index) else {
            return div().into_any_element();
        };
        let state = self.images.borrow().get(&image_ref.url).cloned();
        let actual = match &state {
            Some(ImageState::Ready(loaded)) => loaded.size,
            _ => None,
        };
        let viewport = window.viewport_size();
        let (w, h) = viewer_image_size(
            image_ref,
            actual,
            f32::from(viewport.width) - 2. * MARGIN,
            f32::from(viewport.height) - HEADER - 2. * MARGIN,
        );
        let count = viewer.images.len();
        let index = viewer.index;
        let frame = div()
            .w(px(w))
            .h(px(h))
            .rounded_md()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let body = match state {
            // The full GIF, not the still: opening it is asking to see it move.
            Some(ImageState::Ready(loaded)) => frame
                .child(
                    img(ImageSource::Image(loaded.data))
                        .id(ElementId::Name(format!("viewer-{}", image_ref.url).into()))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element(),
            Some(ImageState::Failed(_)) => frame
                .bg(theme.muted)
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted_foreground)
                .child("Image unavailable")
                .into_any_element(),
            _ => frame
                .bg(theme.muted)
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted_foreground)
                .child("Loading…")
                .into_any_element(),
        };
        let buttons = h_flex()
            .gap_1()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(count > 1, |el| {
                el.child(
                    Button::new("image-viewer-previous")
                        .small()
                        .ghost()
                        .icon(IconName::ChevronLeft)
                        .disabled(index == 0)
                        .on_click(cx.listener(|this, _, _, cx| this.step_image(-1, cx))),
                )
                .child(
                    Button::new("image-viewer-next")
                        .small()
                        .ghost()
                        .icon(IconName::ChevronRight)
                        .disabled(index + 1 >= count)
                        .on_click(cx.listener(|this, _, _, cx| this.step_image(1, cx))),
                )
            })
            .child(
                Button::new("close-image-viewer")
                    .small()
                    .ghost()
                    .label("Close")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_image_viewer(window, cx)),
                    ),
            );
        v_flex()
            .id("image-viewer")
            .absolute()
            .inset_0()
            // Nothing under the viewer should react to the pointer or scroll.
            .occlude()
            .bg(theme.background.opacity(0.94))
            .on_click(cx.listener(|this, _, window, cx| this.close_image_viewer(window, cx)))
            .child(
                h_flex()
                    .flex_none()
                    .h(px(HEADER))
                    .px_4()
                    .child(div().font_weight(FontWeight::BOLD).child(if count > 1 {
                        format!("Image {} of {count}", index + 1)
                    } else {
                        "Image".to_string()
                    }))
                    .child(div().flex_1())
                    .child(buttons),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(body),
            )
            .into_any_element()
    }

    /// The profile side panel: a person's own details over their DM.
    fn render_profile(
        &self,
        open_profile: OpenProfile,
        open_image_viewer: OpenImageViewer,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let Some(person) = self.profile.as_ref() else {
            return div().into_any_element();
        };
        let presence = self.presences.get(&person.display_name);
        let presence_dot = presence.map(|p| Self::presence_color(p.availability.as_str(), theme));
        let availability = presence.map(|p| p.availability.clone());
        let activity = presence.and_then(|p| {
            p.activity
                .as_deref()
                .and_then(|activity| activity_text(activity, &p.availability))
        });
        let last_online = presence
            .and_then(|p| p.last_online.as_deref())
            .and_then(last_online_text);
        // Photos come as raw bytes; decode once when the panel opens.
        let avatar = person.photo.as_ref().and_then(|bytes| {
            image_format(bytes).map(|format| Arc::new(Image::from_bytes(format, bytes.clone())))
        });
        let mail = person.mail.clone();
        let call_url = person
            .dm
            .as_ref()
            .and_then(|dm| self.backend.as_ref().and_then(|b| b.call_url(dm)));
        let thread_w = self.thread_width();
        v_flex()
            .flex_none()
            .w(px(thread_w))
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(48.))
                    .px_4()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().font_weight(FontWeight::BOLD).child("Profile"))
                    .child(div().flex_1())
                    .child(
                        Button::new("close-profile")
                            .small()
                            .ghost()
                            .label("Close")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_profile(window, cx)),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .flex_none()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                div().flex_none().child(
                                    Avatar::new()
                                        .name(person.display_name.clone())
                                        .when_some(avatar.clone(), |el, avatar| el.src(avatar))
                                        .large(),
                                ),
                            )
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::BOLD)
                                            .child(person.display_name.clone()),
                                    )
                                    .when_some(person.job_title.clone(), |el, title| {
                                        el.child(
                                            div()
                                                .text_sm()
                                                .text_color(theme.muted_foreground)
                                                .child(title),
                                        )
                                    }),
                            ),
                    )
                    .when_some(presence_dot, |el, dot| {
                        let detail: Vec<String> =
                            [activity, last_online].into_iter().flatten().collect();
                        el.child(
                            h_flex()
                                .gap_1p5()
                                .text_sm()
                                .child(div().flex_none().size(px(7.)).rounded_full().bg(dot))
                                .when_some(availability.clone(), |el, word| {
                                    el.child(div().child(word))
                                })
                                .when(!detail.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child(detail.join(" · ")),
                                    )
                                }),
                        )
                    })
                    .when_some(mail.clone(), |el, mail| {
                        let copy = mail.clone();
                        // Guests have only their UPN, whose `#EXT#` is no
                        // mailbox; show it but don't offer to mail it.
                        let mailto = (!mail.contains("#EXT#")).then(|| format!("mailto:{mail}"));
                        el.child(
                            h_flex()
                                .gap_1()
                                .text_sm()
                                .child(
                                    div()
                                        .id("profile-email")
                                        .min_w_0()
                                        .truncate()
                                        .when_some(mailto, |el, mailto| {
                                            el.cursor_pointer()
                                                .text_color(theme.link)
                                                .on_click(move |_, _, cx| cx.open_url(&mailto))
                                        })
                                        .child(mail),
                                )
                                .child(
                                    div().flex_none().child(
                                        Button::new("profile-email-copy")
                                            .xsmall()
                                            .ghost()
                                            .icon(Icon::new(IconName::Copy))
                                            .tooltip("Copy address")
                                            .on_click(move |_, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy.clone(),
                                                ))
                                            }),
                                    ),
                                ),
                        )
                    })
                    .children(person.phones.iter().map(|phone| {
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(phone.clone())
                    }))
                    .when_some(call_url.clone(), |el, url| {
                        el.child(
                            h_flex().child(
                                Button::new("profile-call")
                                    .small()
                                    .outline()
                                    .icon(Icon::new(gpui_kit::assets::IconName::Phone))
                                    .label("Call")
                                    .on_click(move |_, _, cx| {
                                        let url = url.clone();
                                        cx.open_url(&url)
                                    }),
                            ),
                        )
                    }),
            )
            .child(div().flex_1().min_h_0().child(Self::render_timeline(
                "profile",
                &self.profile_scroller,
                self.profile_rows.clone(),
                None,
                None,
                None,
                None,
                None,
                open_profile,
                self.images.clone(),
                self.gif_toggles.clone(),
                // The DM under a profile shows the newest page only.
                None,
                self.avatars.clone(),
                open_image_viewer.clone(),
                self.meeting_context(),
            )))
            .into_any_element()
    }
}

impl Snak {
    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let title = match self.selected_conversation() {
            _ if self.showing_timeline => "Timeline".to_string(),
            _ if self.showing_threads => "Threads".to_string(),
            Some(c) if !self.showing_unreads => match c.group() {
                Some(group) => format!("{} › #{}", group.name, c.title),
                None => c.title.clone(),
            },
            _ => "All unreads".to_string(),
        };
        TitleBar::new().child(
            h_flex()
                .w_full()
                .gap_2()
                .pr_2()
                .text_sm()
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Snak"))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(title),
                )
                .child(self.render_account_menu(cx)),
        )
    }

    /// Top right, where Zed (and Teams) keep the signed-in user.
    fn render_account_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let name = self
            .signed_in_as()
            .unwrap_or_else(|| "Not signed in".into());
        let service = self.service_name();
        let view = cx.entity();
        let first_name = name.split_whitespace().next().unwrap_or(&name).to_string();
        Button::new("account")
            .ghost()
            .small()
            .tooltip(name.clone())
            .child(
                h_flex()
                    .gap_1p5()
                    .child(Avatar::new().name(name.clone()).small())
                    .child(div().text_sm().child(first_name)),
            )
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, _| {
                let item = |label: &str, run: fn(&mut Snak, &mut Window, &mut Context<Snak>)| {
                    PopupMenuItem::new(label.to_string()).on_click(
                        window
                            .listener_for(&view, move |this, _, window, cx| run(this, window, cx)),
                    )
                };
                menu.min_w(220.)
                    .label(name.clone())
                    .label(service.clone())
                    .separator()
                    .item(item("Command palette…", |this, window, cx| {
                        this.open_palette(window, cx)
                    }))
                    .item(item("Settings…", |_, _, cx| {
                        let main = cx.entity().downgrade();
                        cx.defer(move |cx| SettingsWindow::open(main, cx));
                    }))
                    .item(item("Cycle theme mode", |this, window, cx| {
                        this.cycle_appearance(window, cx)
                    }))
                    .item(item("Open log file", |_, _, cx| {
                        if let Some(path) = crate::log::path() {
                            cx.open_with_system(&path);
                        }
                    }))
                    .separator()
                    .item(item("Sign out", |this, _, cx| this.sign_out(cx)))
            })
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (dot, state) = if self.live {
            (theme.success, "Live")
        } else {
            (theme.warning, "Polling")
        };
        let mut left = h_flex()
            .gap_1p5()
            .child(div().size(px(7.)).rounded_full().bg(dot))
            .child(state)
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(self.connector.service_name().to_string()),
            );
        if let Some(error) = self.error.clone() {
            left = left.child(
                div()
                    .id("status-error")
                    .ml_3()
                    .max_w(px(640.))
                    .truncate()
                    .cursor_pointer()
                    .text_color(theme.danger)
                    .child(error)
                    .tooltip(|window, cx| Tooltip::new("Click to dismiss").build(window, cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.error = None;
                        cx.notify();
                    })),
            );
        }
        StatusBar::new().text_xs().left(left).right(
            Button::new("appearance")
                .xsmall()
                .ghost()
                .label(format!("Theme: {}", Settings::get(cx).appearance.label()))
                .on_click(cx.listener(|this, _, window, cx| this.cycle_appearance(window, cx))),
        )
    }
}

fn unread_badge(count: u32) -> String {
    if count >= UNREAD_COUNT_LIMIT {
        format!("{UNREAD_COUNT_LIMIT}+")
    } else {
        count.to_string()
    }
}

fn timeline_day_label(day: chrono::NaiveDate) -> String {
    let today = chrono::Local::now().date_naive();
    if day == today {
        "Today".to_string()
    } else if Some(day) == today.pred_opt() {
        "Yesterday".to_string()
    } else {
        day.format("%A %-d %B %Y").to_string()
    }
}

const TIMELINE_LINE_BREAKS: [&str; 6] = ["<br>", "<br/>", "<br />", "</p>", "</div>", "</li>"];

fn timeline_preview(message: &Message) -> String {
    let text = match &message.body {
        Body::Html(html) => {
            let broken = TIMELINE_LINE_BREAKS.iter().fold(html.clone(), |html, tag| {
                html.replace(tag, &format!("{tag}\n"))
            });
            strip_tags(&broken)
        }
        Body::Text(text) => text.clone(),
        Body::Deleted => "deleted".to_string(),
        Body::Event(text) => text.clone(),
        Body::Meeting(meeting) => format!("Meeting: {}", meeting.display_title()),
    };
    let one_line = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    match one_line.as_str() {
        "" => match message.images.len() {
            0 => "No text".to_string(),
            1 => "Image".to_string(),
            n => format!("{n} images"),
        },
        text => text.chars().take(200).collect(),
    }
}

fn render_timeline_row(
    row: &timeline::Row,
    index: usize,
    view: WeakEntity<Snak>,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    match row {
        timeline::Row::Day(day) => div()
            .pt_4()
            .pb_1()
            .text_xs()
            .font_weight(FontWeight::BOLD)
            .text_color(theme.muted_foreground)
            .child(timeline_day_label(*day))
            .into_any_element(),
        timeline::Row::Conversation { id, title, .. } => {
            let id = id.clone();
            div()
                .id(("tl-conv", index))
                .pt_2()
                .pb_1()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.link)
                .cursor_pointer()
                .hover(|s| s.underline())
                .child(title.clone())
                .on_click(move |_, window, cx| {
                    view.update(cx, |this, cx| this.select(id.clone(), window, cx))
                        .ok();
                })
                .into_any_element()
        }
        timeline::Row::Message { message, .. } => {
            let time = message
                .sent_at
                .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
                .unwrap_or_default();
            h_flex()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .gap_3()
                .py_0p5()
                .text_sm()
                .child(
                    div()
                        .flex_none()
                        .w(px(40.))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(time),
                )
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(message.author.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(timeline_preview(message)),
                )
                .into_any_element()
        }
    }
}

impl Render for Snak {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.conversations.is_empty()
            && let Some(id) = self.open_on_load.take()
        {
            cx.defer_in(window, move |this, window, cx| {
                if id.0 == OPEN_TIMELINE {
                    this.show_timeline(&ShowTimeline, window, cx);
                } else {
                    this.select(id, window, cx);
                }
            });
        }
        if !self.conversations.is_empty() && std::mem::take(&mut self.report_on_load) {
            cx.defer_in(window, |this, window, cx| this.report_bug(window, cx));
        }
        for mentions in [&self.composer_mentions, &self.thread_composer_mentions] {
            let (backend, selected) = (self.backend.clone(), self.selected.clone());
            mentions.update(cx, |mentions, cx| {
                mentions.set_conversation(backend, selected, cx)
            });
        }
        // Changes queued by code that had no window at hand.
        if std::mem::take(&mut self.reset_composer) {
            let composer = self.composer.clone();
            window.defer(cx, move |window, cx| {
                composer.update(cx, |composer, cx| composer.set_markdown("", window, cx))
            });
        }
        if std::mem::take(&mut self.reset_thread_composer) {
            let composer = self.thread_composer.clone();
            window.defer(cx, move |window, cx| {
                composer.update(cx, |composer, cx| composer.set_markdown("", window, cx))
            });
        }
        // Only rescue focus if it was in the thread composer that just went
        // away; anywhere else, the user is typing and it stays put.
        if std::mem::take(&mut self.refocus_main)
            && self
                .thread_composer
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| window.focus(&focus, cx));
        }
        let theme = cx.theme();
        let root = div()
            .size_full()
            .track_focus(&self.focus)
            .key_context("Snak")
            .on_action(cx.listener(Self::jump_to))
            .on_action(cx.listener(|_, _: &OpenSettings, _, cx| {
                // The settings window reads this view while rendering, which
                // GPUI forbids while this view is mid-update; open it after.
                let main = cx.entity().downgrade();
                cx.defer(move |cx| SettingsWindow::open(main, cx));
            }))
            .on_action(cx.listener(|this, _: &NextConversation, window, cx| {
                this.step_conversation(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousConversation, window, cx| {
                this.step_conversation(-1, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &CloseThread, window, cx| this.close_thread(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &CommandPalette, window, cx| this.open_palette(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NewDirectMessage, window, cx| this.new_message(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ReportBug, window, cx| this.report_bug(window, cx)))
            .on_action(
                cx.listener(|this, _: &ShowUnreads, window, cx| this.show_unreads(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleUnreadsOnly, _, cx| {
                this.update_prefs(cx, |p| p.unreads_only = !p.unreads_only)
            }))
            .on_action(cx.listener(|this, _: &ToggleStar, _, cx| {
                this.toggle_pref_for_selected(cx, Prefs::toggle_star)
            }))
            .on_action(cx.listener(|this, _: &ToggleMute, _, cx| {
                this.toggle_pref_for_selected(cx, Prefs::toggle_muted)
            }))
            .on_action(cx.listener(|this, _: &SoundTestCall, _, cx| {
                this.place_sound_test(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleHide, _, cx| {
                this.toggle_pref_for_selected(cx, Prefs::toggle_hidden)
            }))
            .on_action(cx.listener(|this, _: &CollapseAll, _, cx| this.set_all_collapsed(true, cx)))
            .on_action(cx.listener(|this, _: &ExpandAll, _, cx| this.set_all_collapsed(false, cx)))
            .on_action(
                cx.listener(|this, _: &CycleTheme, window, cx| this.cycle_appearance(window, cx)),
            )
            .on_action(cx.listener(|this, _: &SignOut, _, cx| this.sign_out(cx)))
            .on_action(cx.listener(Self::edit_last))
            .on_action(cx.listener(Self::open_search))
            .on_action(cx.listener(Self::show_threads))
            .on_action(cx.listener(Self::show_timeline))
            .when(self.resizing.is_some(), |el| {
                el.on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                    this.on_resize_move(event, cx);
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.on_resize_up(cx)),
                )
            })
            .when(self.image_viewer.is_some(), |el| {
                el.on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    match event.keystroke.key.as_str() {
                        "left" => this.step_image(-1, cx),
                        "right" => this.step_image(1, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
            })
            .bg(theme.background)
            .text_color(theme.foreground);

        let open_profile: OpenProfile = {
            let weak = cx.entity().downgrade();
            Arc::new(move |key: String, _: &mut Window, cx: &mut App| {
                weak.update(cx, |this, cx| this.open_profile(key, cx)).ok();
            }) as OpenProfile
        };
        let open_image_viewer: OpenImageViewer = {
            let weak = cx.entity().downgrade();
            Arc::new(
                move |images: Vec<ImageRef>, index: usize, window: &mut Window, cx: &mut App| {
                    weak.update(cx, |this, cx| {
                        this.open_image_viewer(images, index, window, cx)
                    })
                    .ok();
                },
            ) as OpenImageViewer
        };

        match self.screen {
            Screen::Starting => root
                .child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .text_color(theme.muted_foreground)
                        .child(format!("Connecting to {}…", self.connector.service_name())),
                )
                .into_any_element(),
            Screen::Login { .. } => root
                .child(
                    v_flex()
                        .size_full()
                        .child(TitleBar::new())
                        .child(self.render_login(cx)),
                )
                .into_any_element(),
            Screen::Main => root
                .child(
                    v_flex()
                        .size_full()
                        .child(self.render_title_bar(cx))
                        .children(self.render_call_video())
                        .children(self.render_call_bar(cx))
                        .children(self.render_ringing(cx))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_h_0()
                                .child(self.render_sidebar(cx))
                                .child(self.resize_handle(ResizeEdge::Sidebar, cx))
                                .child(self.render_conversation(cx))
                                .when(self.thread_root.is_some(), |el| {
                                    el.child(self.resize_handle(ResizeEdge::Thread, cx)).child(
                                        self.render_thread(
                                            open_profile.clone(),
                                            open_image_viewer.clone(),
                                            cx,
                                        ),
                                    )
                                })
                                .when(self.profile.is_some() && self.thread_root.is_none(), |el| {
                                    el.child(self.resize_handle(ResizeEdge::Thread, cx)).child(
                                        self.render_profile(
                                            open_profile.clone(),
                                            open_image_viewer.clone(),
                                            cx,
                                        ),
                                    )
                                }),
                        )
                        .child(self.render_status_bar(cx)),
                )
                .when(self.image_viewer.is_some(), |el| {
                    el.relative().child(self.render_image_viewer(window, cx))
                })
                .into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    // Not a glob: gpui's `test` attribute macro would shadow the built-in one.
    use super::{
        Body, CallId, ConversationId, ImageFormat, ImageRef, Message, MessageId, Pending, Ringing,
        activity_text, arrived, first_frame_png, image_format, image_size, join_drafts,
        keep_older_rows, meetings_due_on_focus, older_after_prepend, older_after_refetch,
        viewer_image_size,
    };

    #[test]
    fn focus_refetches_meetings_only_when_idle_and_stale() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let recent = now - Duration::from_secs(5);
        let a_minute_and_a_half_ago = now - Duration::from_secs(90);
        let long_ago = now - Duration::from_secs(10 * 60);
        assert!(meetings_due_on_focus(false, None, now));
        assert!(meetings_due_on_focus(false, Some(long_ago), now));
        assert!(meetings_due_on_focus(
            false,
            Some(a_minute_and_a_half_ago),
            now
        ));
        assert!(!meetings_due_on_focus(false, Some(recent), now));
        assert!(!meetings_due_on_focus(true, Some(recent), now));
        assert!(!meetings_due_on_focus(
            true,
            Some(a_minute_and_a_half_ago),
            now
        ));
        assert!(meetings_due_on_focus(true, Some(long_ago), now));
    }

    #[test]
    fn call_duration_shows_minutes_then_hours() {
        assert_eq!(
            super::call_duration(std::time::Duration::from_secs(0)),
            "0:00"
        );
        assert_eq!(
            super::call_duration(std::time::Duration::from_secs(65)),
            "1:05"
        );
        assert_eq!(
            super::call_duration(std::time::Duration::from_secs(3_600 + 62)),
            "1:01:02"
        );
    }

    #[test]
    fn ringing_title_names_the_caller_and_says_when_it_is_a_group_call() {
        let title = |caller: &str, group| {
            Ringing {
                call: CallId("c".into()),
                caller: caller.into(),
                group,
            }
            .title()
        };
        assert_eq!(title("Maja Holm", false), "Maja Holm is calling");
        assert_eq!(
            title("Maja Holm", true),
            "Maja Holm is calling you into a group call"
        );
        assert_eq!(title("", false), "Incoming call");
        assert_eq!(title("", true), "Incoming group call");
    }

    #[test]
    fn activity_that_repeats_availability_is_not_shown_twice() {
        assert_eq!(activity_text("Available", "Available"), None);
        assert_eq!(activity_text("Away", "Away"), None);
    }

    #[test]
    fn activity_that_adds_detail_is_shown() {
        assert_eq!(
            activity_text("InAMeeting", "Busy").as_deref(),
            Some("in a meeting")
        );
        assert_eq!(activity_text("OffWork", "Away").as_deref(), Some("offwork"));
    }

    fn at(mut m: Message, seconds_ago: i64) -> Message {
        m.sent_at = Some(chrono::Utc::now() - chrono::Duration::seconds(seconds_ago));
        m
    }

    #[test]
    fn an_older_copy_of_the_same_text_is_not_the_new_message() {
        let local = Pending {
            conversation: ConversationId("c".into()),
            reply_to: None,
            message: message("pending-2", "me", Body::Text("ok".into()), true),
            seen: ["1".to_string()].into_iter().map(MessageId).collect(),
        };
        // Seconds old, but already on screen when the second "ok" was sent.
        let earlier = at(
            message("1", "me", Body::Html("<p>ok</p>".into()), false),
            10,
        );
        assert!(!arrived(&[earlier], &local));
        let just_now = at(message("2", "me", Body::Html("<p>ok</p>".into()), false), 0);
        assert!(arrived(&[just_now], &local));
    }

    #[test]
    fn two_quick_sends_of_the_same_text_each_need_their_own_copy() {
        let first = Pending {
            conversation: ConversationId("c".into()),
            reply_to: None,
            message: message("pending-1", "me", Body::Text("ok".into()), true),
            seen: std::collections::HashSet::default(),
        };
        let second = Pending {
            message: message("pending-2", "me", Body::Text("ok".into()), true),
            ..first.clone()
        };
        let copy = at(message("9", "me", Body::Html("<p>ok</p>".into()), false), 0);
        let mut claimed = std::collections::HashSet::new();
        let id = super::arrival(std::slice::from_ref(&copy), &first, &claimed).expect("first");
        claimed.insert(id);
        assert!(super::arrival(&[copy], &second, &claimed).is_none());
    }

    #[test]
    fn a_page_shift_keeps_rows_already_shown() {
        let old: Vec<Message> = (1..=3)
            .map(|i| {
                at(
                    message(&i.to_string(), "a", Body::Text("x".into()), false),
                    100 - i,
                )
            })
            .collect();
        let new: Vec<Message> = (2..=4)
            .map(|i| {
                at(
                    message(&i.to_string(), "a", Body::Text("x".into()), false),
                    100 - i,
                )
            })
            .collect();
        let ids: Vec<String> = keep_older_rows(&old, new, Some(super::MAX_ROWS))
            .into_iter()
            .map(|m| m.id.0)
            .collect();
        assert_eq!(ids, ["1", "2", "3", "4"]);
    }

    #[test]
    fn a_refetch_keeps_the_cursor_of_pages_loaded_before_it() {
        let rows = |ids: std::ops::RangeInclusive<i64>| -> Vec<Message> {
            ids.map(|i| {
                at(
                    message(&i.to_string(), "a", Body::Text("x".into()), false),
                    100 - i,
                )
            })
            .collect()
        };
        let cursor = |s: &str| Some(s.to_string());
        // 1..=3 came from an older page, 4..=6 from the newest one.
        let old = rows(1..=6);
        let new = rows(4..=7);
        let first = new.first().map(|m| m.id.clone());
        let merged = keep_older_rows(&old, new, Some(super::MAX_ROWS));
        assert_eq!(
            older_after_refetch(
                &old,
                &merged,
                first.as_ref(),
                cursor("page3"),
                cursor("page2")
            ),
            cursor("page3")
        );
        // History already ran out above row 1; the fresh cursor would
        // reopen it.
        assert_eq!(
            older_after_refetch(&old, &merged, first.as_ref(), None, cursor("page2")),
            None
        );

        // Nothing loaded yet: the fetched page's cursor is the only one.
        let new = rows(4..=7);
        let first = new.first().map(|m| m.id.clone());
        let merged = keep_older_rows(&[], new, Some(super::MAX_ROWS));
        assert_eq!(
            older_after_refetch(&[], &merged, first.as_ref(), None, cursor("page2")),
            cursor("page2")
        );

        // The fetched page reaches back past everything shown.
        let old = rows(4..=6);
        let new = rows(2..=7);
        let first = new.first().map(|m| m.id.clone());
        let merged = keep_older_rows(&old, new, Some(super::MAX_ROWS));
        assert_eq!(
            older_after_refetch(
                &old,
                &merged,
                first.as_ref(),
                cursor("old"),
                cursor("page2")
            ),
            cursor("page2")
        );
    }

    #[test]
    fn the_row_cap_waits_for_the_reader_and_keeps_the_fresh_cursor() {
        let rows = |ids: std::ops::RangeInclusive<i64>| -> Vec<Message> {
            ids.map(|i| {
                at(
                    message(&i.to_string(), "a", Body::Text("x".into()), false),
                    100 - i,
                )
            })
            .collect()
        };
        let cursor = |s: &str| Some(s.to_string());
        let old = rows(1..=6);
        let new = rows(4..=7);
        let first = new.first().map(|m| m.id.clone());

        // Scrolled up into history: nothing is trimmed, so the cursor
        // that reached row 1 still holds.
        let merged = keep_older_rows(&old, new.clone(), None);
        assert_eq!(merged.len(), 7);
        assert_eq!(
            older_after_refetch(
                &old,
                &merged,
                first.as_ref(),
                cursor("deep"),
                cursor("page2")
            ),
            cursor("deep")
        );

        // At the bottom and over the cap: only the fresh page stays, with
        // its own cursor, and no rows are left between it and the next page.
        let merged = keep_older_rows(&old, new, Some(5));
        let ids: Vec<&str> = merged.iter().map(|m| m.id.0.as_str()).collect();
        assert_eq!(ids, ["4", "5", "6", "7"]);
        assert_eq!(
            older_after_refetch(
                &old,
                &merged,
                first.as_ref(),
                cursor("deep"),
                cursor("page2")
            ),
            cursor("page2")
        );
    }

    #[test]
    fn an_empty_older_page_keeps_paging_while_the_cursor_moves() {
        let next = Some("b".to_string());
        assert_eq!(older_after_prepend("a", next.clone(), false), next);
        assert_eq!(older_after_prepend("a", next.clone(), true), next);
        assert_eq!(older_after_prepend("b", next.clone(), false), None);
        assert_eq!(older_after_prepend("b", next.clone(), true), next);
        assert_eq!(older_after_prepend("a", None, false), None);
    }

    #[test]
    fn failed_text_joins_what_was_typed_since() {
        let join = |failed: &str, current: &str| {
            join_drafts(
                &snak_composer::Draft::new(failed),
                &snak_composer::Draft::new(current),
            )
            .text
        };
        assert_eq!(join("failed", ""), "failed");
        assert_eq!(join("failed", "new"), "new\n\nfailed");
        assert_eq!(join("", "new"), "new");
    }

    #[test]
    fn failed_mentions_stay_mentions_when_joined() {
        let failed = snak_composer::Draft {
            text: "@Maja hi".into(),
            tokens: vec![snak_composer::Token {
                range: 0..5,
                key: "maja".into(),
            }],
        };
        let joined = join_drafts(&failed, &snak_composer::Draft::new("new"));
        assert_eq!(joined.text, "new\n\n@Maja hi");
        assert_eq!(joined.token_text(&joined.tokens[0]), Some("@Maja"));
    }

    fn message(id: &str, author: &str, body: Body, pending: bool) -> Message {
        Message {
            id: MessageId(id.into()),
            author: author.into(),
            author_id: Some(author.into()),
            sent_at: Some(chrono::Utc::now()),
            body,
            edited: false,
            reactions: Vec::new(),
            images: Vec::new(),
            replies: Vec::new(),
            pending,
            mentions_me: false,
        }
    }

    #[test]
    fn only_web_mail_and_teams_links_open() {
        assert!(super::is_safe_link("https://example.com"));
        assert!(super::is_safe_link("HTTPS://example.com"));
        assert!(super::is_safe_link("mailto:a@b.c"));
        for bad in [
            "file:///Applications/Calculator.app",
            "smb://host/share",
            "x-apple.systempreferences:",
            "javascript:alert(1)",
            "",
            "https",
            "https:",
            "notes.html",
        ] {
            assert!(!super::is_safe_link(bad), "{bad}");
        }
    }

    #[test]
    fn sent_message_is_matched_to_the_services_copy() {
        let local = Pending {
            conversation: ConversationId("c".into()),
            reply_to: Some(MessageId("root".into())),
            message: message("pending-1", "me", Body::Text("a & b\nnext".into()), true),
            seen: std::collections::HashSet::default(),
        };
        let mut root = message("root", "other", Body::Text("post".into()), false);
        assert!(!arrived(std::slice::from_ref(&root), &local));
        root.replies.push(message(
            "42",
            "me",
            Body::Html("<p>a &amp; b<br>next</p>".into()),
            false,
        ));
        assert!(arrived(&[root.clone()], &local));
        root.replies[0].author_id = Some("someone else".into());
        assert!(!arrived(&[root], &local));
    }

    #[test]
    fn a_formatted_message_is_matched_to_the_services_copy() {
        let html = snak_composer::to_html("**bold** and `code`\nnext", super::is_safe_link);
        let local = Pending {
            conversation: ConversationId("c".into()),
            reply_to: None,
            message: message("pending-1", "me", Body::Html(html), true),
            seen: std::collections::HashSet::default(),
        };
        let copy = message(
            "42",
            "me",
            Body::Html("<p><strong>bold</strong> and <code>code</code><br>\nnext</p>".into()),
            false,
        );
        assert!(arrived(&[copy], &local));
    }

    #[test]
    fn a_pending_message_needs_its_spaces_to_match() {
        let local = Pending {
            conversation: ConversationId("c".into()),
            reply_to: None,
            message: message("pending-1", "me", Body::Text("a b".into()), true),
            seen: std::collections::HashSet::default(),
        };
        let joined = message("42", "me", Body::Html("<p>ab</p>".into()), false);
        assert!(!arrived(&[joined], &local));
        let spaced = message("43", "me", Body::Html("<p>a  <b></b>b</p>".into()), false);
        assert!(arrived(&[spaced], &local));
    }

    #[test]
    fn a_pending_message_with_no_visible_text_matches_nothing() {
        let html = snak_composer::to_html("`   `", super::is_safe_link);
        let local = Pending {
            conversation: ConversationId("c".into()),
            reply_to: None,
            message: message("pending-1", "me", Body::Html(html), true),
            seen: std::collections::HashSet::default(),
        };
        let other = message(
            "42",
            "me",
            Body::Html("<p><code> </code></p>".into()),
            false,
        );
        assert!(!arrived(&[other], &local));
    }

    #[test]
    fn sending_turns_markdown_into_safe_html() {
        assert_eq!(
            snak_composer::to_html(
                "[ok](https://a.b) [bad](javascript:x) [app](msteams:/l) <b>",
                super::is_safe_link
            ),
            "<p><a href=\"https://a.b\">ok</a> [bad](javascript:x) <a href=\"msteams:/l\">app</a> &lt;b&gt;</p>"
        );
    }

    fn gif(frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut out);
            for i in 0..frames {
                let pixel = image::Rgba([(i * 80) as u8, 0, 0, 255]);
                let frame = image::Frame::new(image::RgbaImage::from_pixel(4, 3, pixel));
                encoder.encode_frame(frame).expect("encodes");
            }
        }
        out
    }

    #[test]
    fn animated_gifs_get_a_still_and_single_frames_do_not() {
        assert!(first_frame_png(&gif(3)).is_some());
        assert!(first_frame_png(&gif(1)).is_none());
        assert_eq!(image_format(&gif(1)), Some(ImageFormat::Gif));
    }

    #[test]
    fn real_size_beats_reported_size_and_keeps_aspect() {
        let reported = ImageRef {
            url: String::default(),
            width: Some(717.),
            height: Some(146.),
        };
        assert_eq!(image_size(&reported, Some((200, 100))), (200., 100.));
        let (w, h) = image_size(&reported, None);
        assert_eq!(w, 360.);
        assert!((h - 146. * 360. / 717.).abs() < 0.01);
        let (w, h) = image_size(&reported, Some((1000, 1000)));
        assert_eq!((w, h), (300., 300.));
    }

    #[test]
    fn viewer_fills_the_window_without_upscaling() {
        let image = ImageRef {
            url: String::default(),
            width: None,
            height: None,
        };
        assert_eq!(
            viewer_image_size(&image, Some((4000, 2000)), 1200., 700.),
            (1200., 600.)
        );
        assert_eq!(
            viewer_image_size(&image, Some((300, 200)), 1200., 700.),
            (300., 200.)
        );
        assert_eq!(
            viewer_image_size(&image, Some((100, 100)), -50., 0.),
            (64., 64.)
        );
    }
}

#[cfg(test)]
mod ui_tests {
    use std::time::Duration;

    use gpui_kit::TestAppContext;

    use super::{Body, ConversationId, Screen, Snak, same_emoji};
    use crate::{settings::Settings, theme};

    const DEMO_READY_WITHIN: Duration = Duration::from_secs(10);

    fn open_demo(cx: &mut TestAppContext) -> gpui_kit::WindowHandle<Snak> {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_kit::init(cx);
            theme::install(cx);
            cx.set_global(Settings::default());
        });
        cx.add_window(|window, cx| Snak::new(crate::demo_connector(), window, cx))
    }

    /// Backend calls run on tokio threads the test scheduler can't see, so
    /// poll in real time until `ready` holds.
    fn wait_for(
        cx: &mut TestAppContext,
        window: gpui_kit::WindowHandle<Snak>,
        ready: impl Fn(&Snak) -> bool,
    ) -> bool {
        const STEP: Duration = Duration::from_millis(20);
        let start = std::time::Instant::now();
        while start.elapsed() < DEMO_READY_WITHIN {
            cx.run_until_parked();
            if window.read_with(cx, |snak, _| ready(snak)).unwrap_or(false) {
                return true;
            }
            std::thread::sleep(STEP);
            cx.executor().advance_clock(STEP);
        }
        false
    }

    fn signed_in(cx: &mut TestAppContext) -> gpui_kit::WindowHandle<Snak> {
        let window = open_demo(cx);
        assert!(wait_for(cx, window, |snak| matches!(
            snak.screen,
            Screen::Main
        ) && !snak
            .conversations
            .is_empty()));
        window
    }

    fn open(cx: &mut TestAppContext, window: gpui_kit::WindowHandle<Snak>, id: &str) {
        let id = ConversationId(id.into());
        window
            .update(cx, |snak, window, cx| snak.select(id, window, cx))
            .expect("window open");
    }

    fn show_timeline(cx: &mut TestAppContext, window: gpui_kit::WindowHandle<Snak>) {
        window
            .update(cx, |snak, window, cx| {
                snak.show_timeline(&super::ShowTimeline, window, cx)
            })
            .expect("window open");
    }

    fn timeline_times(snak: &Snak) -> Vec<chrono::DateTime<chrono::Utc>> {
        snak.timeline_rows
            .iter()
            .filter_map(|r| match r {
                crate::timeline::Row::Message { message, .. } => message.sent_at,
                _ => None,
            })
            .collect()
    }

    #[gpui_kit::test]
    fn the_timeline_runs_newest_to_oldest_and_opens_on_the_latest_message(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        show_timeline(cx, window);
        assert!(wait_for(cx, window, |snak| !snak.timeline_loading
            && !snak.timeline_rows.is_empty()));
        let (times, newest) = window
            .read_with(cx, |snak, _| {
                let newest = snak
                    .conversations
                    .iter()
                    .filter_map(|c| c.last_activity)
                    .max();
                (timeline_times(snak), newest)
            })
            .expect("window open");
        assert!(times.windows(2).all(|w| w[0] >= w[1]));
        assert_eq!(times.first().copied(), newest);
    }

    #[gpui_kit::test]
    fn coming_back_to_the_timeline_reuses_what_it_loaded(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        show_timeline(cx, window);
        assert!(wait_for(cx, window, |snak| !snak.timeline_loading
            && !snak.timeline_rows.is_empty()));
        let loaded = window
            .read_with(cx, |snak, _| snak.timeline_rows.len())
            .expect("window open");
        open(cx, window, "eng-backend");
        show_timeline(cx, window);
        let (loading, rows) = window
            .read_with(cx, |snak, _| {
                (snak.timeline_task.is_some(), snak.timeline_rows.len())
            })
            .expect("window open");
        assert!(!loading);
        assert_eq!(rows, loaded);
    }

    #[gpui_kit::test]
    fn reaching_the_end_of_the_timeline_loads_older_messages(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        show_timeline(cx, window);
        assert!(wait_for(cx, window, |snak| !snak.timeline_loading
            && !snak.timeline_rows.is_empty()));
        let (before, oldest_before) = window
            .update(cx, |snak, _, cx| {
                let last = snak.timeline_rows.len() - 1;
                snak.timeline_list.scroll_to(gpui_kit::ListOffset {
                    item_ix: last,
                    offset_in_item: gpui_kit::px(0.),
                });
                snak.check_timeline_older(cx);
                (
                    snak.timeline_rows.len(),
                    timeline_times(snak).last().copied(),
                )
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| snak.timeline_rows.len() > before));
        let oldest_after = window
            .read_with(cx, |snak, _| timeline_times(snak).last().copied())
            .expect("window open");
        assert!(oldest_after < oldest_before);
    }

    #[gpui_kit::test]
    fn jumping_to_a_date_pages_back_until_that_day_shows(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        show_timeline(cx, window);
        assert!(wait_for(cx, window, |snak| !snak.timeline_loading
            && !snak.timeline_rows.is_empty()));
        let day = (chrono::Local::now() - chrono::Duration::days(3)).date_naive();
        let shown_before = window
            .read_with(cx, |snak, _| snak.timeline.shows_day(day))
            .expect("window open");
        assert!(!shown_before);
        window
            .update(cx, |snak, _, cx| snak.jump_timeline_to(day, cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| snak.timeline_jump.is_none()
            && snak.timeline_older_task.is_none()));
        let (shown, top, rows) = window
            .read_with(cx, |snak, _| {
                (
                    snak.timeline.shows_day(day),
                    snak.timeline_list.logical_scroll_top().item_ix,
                    snak.timeline_rows.clone(),
                )
            })
            .expect("window open");
        assert!(shown);
        let target = crate::timeline::first_row_from(&rows, day).expect("the day's heading");
        assert!(top > 0 && top <= target, "top {top}, heading {target}");
    }

    #[gpui_kit::test]
    fn unread_dots_carry_the_count_until_the_conversation_is_opened(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        let count = |snak: &Snak, id: &str| {
            snak.unread_counts
                .get(&ConversationId(id.into()))
                .and_then(|known| known.count)
        };
        assert!(wait_for(cx, window, |snak| count(snak, "eng-backend")
            == Some(3)
            && count(snak, "cx-alpha") == Some(24)));
        open(cx, window, "eng-backend");
        assert!(wait_for(cx, window, |snak| count(snak, "eng-backend").is_none()));
    }

    #[test]
    fn unread_badges_stop_counting_at_the_limit() {
        assert_eq!(super::unread_badge(1), "1");
        assert_eq!(super::unread_badge(19), "19");
        assert_eq!(super::unread_badge(20), "20+");
        assert_eq!(super::unread_badge(24), "20+");
    }

    #[test]
    fn timeline_previews_squeeze_stripped_markup_onto_one_line() {
        let message = super::Message {
            id: super::MessageId("m".into()),
            author: "A".into(),
            author_id: None,
            sent_at: None,
            body: Body::Text("Scope agreed\n\nEstimate  due   Friday\n".into()),
            edited: false,
            reactions: Vec::new(),
            images: Vec::new(),
            replies: Vec::new(),
            pending: false,
            mentions_me: false,
        };
        assert_eq!(
            super::timeline_preview(&message),
            "Scope agreed · Estimate due Friday"
        );
        let list = super::Message {
            body: Body::Html("<ul><li>Scope agreed</li><li>Estimate due Friday</li></ul>".into()),
            ..message
        };
        assert_eq!(
            super::timeline_preview(&list),
            "Scope agreed · Estimate due Friday"
        );
    }

    #[gpui_kit::test]
    fn a_team_left_out_of_the_timeline_drops_its_channels(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        show_timeline(cx, window);
        assert!(wait_for(cx, window, |snak| !snak.timeline_loading
            && !snak.timeline_rows.is_empty()));
        let team = window
            .read_with(cx, |snak, _| {
                snak.conversations
                    .iter()
                    .find_map(|c| c.group().map(|g| g.id.clone()))
            })
            .expect("window open")
            .expect("demo has a team");
        window
            .update(cx, |snak, _, cx| {
                snak.prefs
                    .timeline_excluded
                    .insert(crate::prefs::team_key(&team));
                snak.apply_timeline_exclusions(cx);
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| snak.timeline_task.is_none()));
        let leaked = window
            .read_with(cx, |snak, _| {
                snak.timeline_rows.iter().any(|r| match r {
                    crate::timeline::Row::Message { conversation, .. } => snak
                        .conversations
                        .iter()
                        .any(|c| &c.id == conversation && c.group().is_some_and(|g| g.id == team)),
                    _ => false,
                })
            })
            .expect("window open");
        assert!(!leaked);
    }

    fn row_texts(snak: &Snak) -> Vec<String> {
        snak.rows
            .iter()
            .map(|m| match &m.body {
                Body::Html(html) => html.clone(),
                Body::Text(text) => text.clone(),
                _ => String::new(),
            })
            .collect()
    }

    #[gpui_kit::test]
    fn opening_a_conversation_shows_its_messages(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "eng-backend");
        assert!(wait_for(cx, window, |snak| row_texts(snak)
            .iter()
            .any(|t| t.contains("Seeing timeouts on"))));
    }

    #[gpui_kit::test]
    fn a_sent_message_shows_in_the_conversation(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, window, cx| {
                snak.composer.update(cx, |composer, cx| {
                    composer.set_markdown("lunch at 12?", window, cx)
                });
                snak.send(false, window, cx);
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| {
            snak.rows.iter().any(|m| {
                !m.pending && matches!(&m.body, Body::Html(h) if h.contains("lunch at 12?"))
            })
        }));
    }

    #[gpui_kit::test]
    fn a_message_typed_in_markdown_is_sent_formatted(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, window, cx| {
                snak.composer.update(cx, |composer, cx| {
                    composer.set_markdown("**ship** it\n- today", window, cx)
                });
                snak.send(false, window, cx);
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| {
            snak.rows.iter().any(|m| {
                !m.pending
                    && matches!(&m.body, Body::Html(h) if h.contains("<p><b>ship</b> it</p><ul><li>today</li></ul>"))
            })
        }));
    }

    fn releases_post(snak: &Snak) -> Option<&super::Message> {
        snak.rows.iter().find(|m| match &m.body {
            Body::Html(html) => html.contains("Release 4.2"),
            _ => false,
        })
    }

    fn reaction(snak: &Snak, key: &str) -> Option<(usize, bool)> {
        releases_post(snak)?
            .reactions
            .iter()
            .find(|r| r.key == key)
            .map(|r| (r.count, r.mine))
    }

    fn react(
        cx: &mut TestAppContext,
        window: gpui_kit::WindowHandle<Snak>,
        key: &str,
        emoji: &str,
        on: bool,
    ) {
        let (key, emoji) = (key.to_string(), emoji.to_string());
        window
            .update(cx, |snak, _, cx| {
                let id = releases_post(snak).expect("release post shown").id.clone();
                snak.set_reaction(id, key, emoji, on, cx);
            })
            .expect("window open");
    }

    #[gpui_kit::test]
    fn reacting_adds_mine_and_survives_the_refetch(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "eng-releases");
        assert!(wait_for(cx, window, |snak| releases_post(snak).is_some()));
        react(cx, window, "heart", "❤️", true);
        let shown_at_once = window
            .read_with(cx, |snak, _| reaction(snak, "heart"))
            .expect("window open");
        assert_eq!(shown_at_once, Some((1, true)));
        std::thread::sleep(Duration::from_millis(200));
        assert!(wait_for(cx, window, |snak| reaction(snak, "heart")
            == Some((1, true))));
    }

    #[gpui_kit::test]
    fn an_emoji_from_the_picker_becomes_my_reaction(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "eng-releases");
        assert!(wait_for(cx, window, |snak| releases_post(snak).is_some()));
        window
            .update(cx, |snak, _, cx| {
                snak.reaction_target = releases_post(snak).map(|m| m.id.clone());
                let duck = crate::emoji::by_shortcode("duck").expect("bundled");
                snak.reaction_picker.update(cx, |_, cx| {
                    cx.emit(crate::emoji_picker::PickerEvent::Picked(duck))
                });
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| reaction(snak, "🦆") == Some((1, true))));
        let closed = window
            .read_with(cx, |snak, _| snak.reaction_target.is_none())
            .expect("window open");
        assert!(closed);
    }

    #[gpui_kit::test]
    fn picking_an_emoji_that_already_has_a_chip_joins_that_chip(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "eng-releases");
        assert!(wait_for(cx, window, |snak| reaction(snak, "like") == Some((2, true))));
        react(cx, window, "like", "👍", false);
        assert!(wait_for(cx, window, |snak| reaction(snak, "like")
            == Some((1, false))));
        window
            .update(cx, |snak, _, cx| {
                snak.reaction_target = releases_post(snak).map(|m| m.id.clone());
                let thumbs = crate::emoji::by_shortcode("+1").expect("bundled");
                snak.reaction_picker.update(cx, |_, cx| {
                    cx.emit(crate::emoji_picker::PickerEvent::Picked(thumbs))
                });
            })
            .expect("window open");
        let chips = |snak: &Snak| {
            releases_post(snak).map(|m| {
                m.reactions
                    .iter()
                    .filter(|r| same_emoji(&r.emoji, "👍"))
                    .map(|r| (r.key.clone(), r.count, r.mine))
                    .collect::<Vec<_>>()
            })
        };
        let at_once = window
            .read_with(cx, |snak, _| chips(snak))
            .expect("window open");
        assert_eq!(at_once, Some(vec![("like".to_string(), 2, true)]));
        std::thread::sleep(Duration::from_millis(200));
        assert!(wait_for(cx, window, |snak| chips(snak)
            == Some(vec![("like".to_string(), 2, true)])));
    }

    #[gpui_kit::test]
    fn taking_back_my_reaction_leaves_the_others(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "eng-releases");
        assert!(wait_for(cx, window, |snak| reaction(snak, "like") == Some((2, true))));
        react(cx, window, "like", "👍", false);
        assert!(wait_for(cx, window, |snak| reaction(snak, "like")
            == Some((1, false))));
    }

    #[cfg(feature = "calls")]
    fn call(snak: &Snak) -> Option<(Option<String>, String, bool, bool)> {
        snak.active_call.as_ref().map(|c| {
            (
                c.call.as_ref().map(|id| id.0.clone()),
                c.with.clone(),
                c.connected_at.is_some(),
                c.muted,
            )
        })
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn answering_a_ringing_call_connects_it_and_hanging_up_ends_it(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        window
            .update(cx, |snak, _, cx| {
                snak.ring(
                    super::CallId("demo-call".into()),
                    "Maja Holm".into(),
                    false,
                    cx,
                );
                snak.answer_call(cx);
                assert!(snak.ringing.is_none());
                assert_eq!(
                    call(snak),
                    Some((Some("demo-call".into()), "Maja Holm".into(), false, false))
                );
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| call(snak).is_some_and(|c| c.2)));
        window
            .update(cx, |snak, _, cx| snak.hang_up(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| snak.active_call.is_none()));
    }

    #[cfg(feature = "calls")]
    fn video_shown(snak: &Snak) -> Option<u64> {
        snak.active_call
            .as_ref()?
            .video
            .as_ref()
            .map(|(sequence, _)| *sequence)
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn a_video_call_shows_the_far_end_and_keeps_it_moving(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, _, cx| snak.start_call(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| video_shown(snak).is_some()));
        let first = window
            .read_with(cx, |snak, _| video_shown(snak))
            .expect("window open")
            .unwrap_or_default();
        assert!(wait_for(cx, window, |snak| video_shown(snak)
            .is_some_and(|n| n > first)));
    }

    #[cfg(feature = "calls")]
    fn ticked(snak: &Snak, kind: super::DeviceKind) -> Vec<String> {
        snak.device_options(kind)
            .into_iter()
            .filter(|o| o.checked)
            .map(|o| o.label)
            .collect()
    }

    #[cfg(feature = "calls")]
    fn self_view_shown(snak: &Snak) -> Option<u64> {
        snak.active_call
            .as_ref()?
            .self_view
            .as_ref()
            .map(|(sequence, _)| *sequence)
    }

    #[cfg(feature = "calls")]
    fn in_a_call(cx: &mut TestAppContext) -> gpui_kit::WindowHandle<Snak> {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, _, cx| snak.start_call(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| {
            call(snak).is_some_and(|c| c.2) && !snak.devices.is_empty()
        }));
        window
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn the_device_menu_offers_each_device_with_the_default_ticked(cx: &mut TestAppContext) {
        use super::DeviceKind;
        let window = in_a_call(cx);
        window
            .read_with(cx, |snak, _| {
                assert_eq!(
                    snak.device_kinds(),
                    [
                        DeviceKind::Microphone,
                        DeviceKind::Speaker,
                        DeviceKind::Camera
                    ]
                );
                let cameras: Vec<String> = snak
                    .device_options(DeviceKind::Camera)
                    .into_iter()
                    .map(|o| o.label)
                    .collect();
                assert_eq!(
                    cameras,
                    ["System default", "FaceTime HD Camera", "Desk Camera"]
                );
                for kind in DeviceKind::ALL {
                    assert_eq!(ticked(snak, kind), ["System default"]);
                }
            })
            .expect("window open");
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn picking_from_the_device_menu_with_the_keyboard_chooses_a_microphone(
        cx: &mut TestAppContext,
    ) {
        use super::DeviceKind;
        let window = in_a_call(cx);
        let mut visual = gpui_kit::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        let button = visual
            .debug_bounds("call-devices")
            .expect("the device menu button is drawn in the call bar");
        visual.simulate_click(button.center(), gpui_kit::Modifiers::none());
        visual.run_until_parked();
        visual.simulate_keystrokes("down down down enter");
        visual.run_until_parked();
        assert!(wait_for(cx, window, |snak| {
            ticked(snak, DeviceKind::Microphone) == ["MacBook Pro Microphone"]
        }));
        window
            .read_with(cx, |snak, _| {
                assert_eq!(
                    snak.prefs.call_devices.get(DeviceKind::Microphone),
                    Some("MacBook Pro Microphone")
                );
            })
            .expect("window open");
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn choosing_another_camera_mid_call_switches_the_self_view(cx: &mut TestAppContext) {
        use super::DeviceKind;
        let window = in_a_call(cx);
        window
            .update(cx, |snak, _, cx| snak.toggle_camera(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| self_view_shown(snak).is_some()));
        let before = window
            .read_with(cx, |snak, _| self_view_shown(snak))
            .expect("window open");
        window
            .update(cx, |snak, _, cx| {
                snak.choose_device(DeviceKind::Camera, Some("Desk Camera".into()), cx)
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| {
            self_view_shown(snak).is_some() && self_view_shown(snak) != before
        }));
        window
            .read_with(cx, |snak, _| {
                assert_eq!(ticked(snak, DeviceKind::Camera), ["Desk Camera"]);
                assert!(snak.active_call.as_ref().is_some_and(|c| c.camera_on));
            })
            .expect("window open");
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn a_saved_device_that_is_missing_shows_the_default_in_use(cx: &mut TestAppContext) {
        use super::DeviceKind;
        let window = in_a_call(cx);
        window
            .update(cx, |snak, _, cx| {
                snak.choose_device(DeviceKind::Speaker, Some("Unplugged headset".into()), cx)
            })
            .expect("window open");
        window
            .read_with(cx, |snak, _| {
                assert_eq!(ticked(snak, DeviceKind::Speaker), ["System default"]);
            })
            .expect("window open");
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn a_failed_switch_shows_an_error_and_goes_back_to_what_worked(cx: &mut TestAppContext) {
        use super::DeviceKind;
        let window = in_a_call(cx);
        let busy = || Some("Meeting Room Display".to_string());
        window
            .update(cx, |snak, _, cx| {
                snak.choose_device(DeviceKind::Speaker, busy(), cx)
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| snak.error.is_some()));
        window
            .update(cx, |snak, _, cx| {
                assert!(snak.devices_failed.contains(&DeviceKind::Speaker));
                assert_eq!(snak.prefs.call_devices.get(DeviceKind::Speaker), None);
                assert_eq!(ticked(snak, DeviceKind::Speaker), ["System default"]);
                snak.error = None;
                snak.choose_device(DeviceKind::Speaker, busy(), cx);
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| snak.error.is_some()));
        window
            .update(cx, |snak, _, cx| {
                snak.error = None;
                snak.choose_device(DeviceKind::Speaker, None, cx);
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| !snak
            .devices_failed
            .contains(&DeviceKind::Speaker)));
        window
            .read_with(cx, |snak, _| assert!(snak.error.is_none()))
            .expect("window open");
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn a_device_that_fails_in_my_call_shows_an_error(cx: &mut TestAppContext) {
        let window = in_a_call(cx);
        let failed = |call: &str| snak_chat::Event::CallDeviceFailed {
            call: super::CallId(call.into()),
            message: "No speaker opened".into(),
        };
        window
            .update(cx, |snak, _, cx| {
                snak.error = None;
                snak.on_event(failed("some-other-call"), cx);
                assert!(snak.error.is_none());
                let mine = snak
                    .active_call
                    .as_ref()
                    .and_then(|c| c.call.clone())
                    .expect("the call has an id");
                snak.on_event(failed(&mine.0), cx);
                assert_eq!(snak.error.as_deref(), Some("No speaker opened"));
            })
            .expect("window open");
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn the_open_palette_picks_up_a_device_plugged_in_meanwhile(cx: &mut TestAppContext) {
        let window = in_a_call(cx);
        window
            .update(cx, |snak, _, cx| {
                let lists = snak.attach_test_palette();
                assert!(
                    !lists
                        .borrow()
                        .device_names()
                        .contains(&"USB Headset".into())
                );
                snak.devices.microphones.push("USB Headset".into());
                snak.refresh_palette_devices(cx);
                assert!(
                    lists
                        .borrow()
                        .device_names()
                        .contains(&"USB Headset".into())
                );
            })
            .expect("window open");
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn the_device_revision_moves_only_when_devices_or_the_choice_change(cx: &mut TestAppContext) {
        use super::DeviceKind;
        let window = in_a_call(cx);
        let revision = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |snak, _| snak.devices_revision())
                .expect("window open")
        };
        let before = revision(cx);
        window
            .update(cx, |snak, _, cx| snak.refresh_devices(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| !snak.devices_listing));
        assert_eq!(revision(cx), before);
        window
            .update(cx, |snak, _, cx| {
                snak.choose_device(DeviceKind::Camera, Some("Desk Camera".into()), cx)
            })
            .expect("window open");
        let chosen = revision(cx);
        assert!(chosen > before);
        window
            .update(cx, |snak, _, cx| snak.end_session(false, cx))
            .expect("window open");
        assert!(
            revision(cx) > chosen,
            "signing out empties the device lists"
        );
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn a_call_the_backend_already_had_shows_as_connected(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        window
            .update(cx, |snak, _, cx| {
                snak.adopt_call(super::CallId("demo-call".into()), "Maja Holm".into(), cx)
            })
            .expect("window open");
        assert_eq!(
            window
                .read_with(cx, |snak, _| call(snak))
                .expect("window open"),
            Some((Some("demo-call".into()), "Maja Holm".into(), true, false))
        );
    }

    #[test]
    fn the_self_view_is_mirrored_and_the_far_end_is_not() {
        let frame = super::VideoFrame {
            width: 2,
            height: 1,
            bgra: vec![1, 1, 1, 255, 2, 2, 2, 255].into(),
            sequence: 1,
        };
        let first_pixel = |facing| {
            let image = super::video_image(&frame, facing).expect("an image");
            image.as_bytes(0).map(|bytes| bytes[0])
        };
        assert_eq!(first_pixel(super::Facing::AsSent), Some(1));
        assert_eq!(first_pixel(super::Facing::Mirrored), Some(2));
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn the_camera_button_turns_my_video_on_and_off(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, _, cx| snak.start_call(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| call(snak).is_some_and(|c| c.2)));
        let camera = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |snak, _| snak.active_call.as_ref().map(|c| c.camera_on))
                .expect("window open")
        };
        window
            .update(cx, |snak, _, cx| snak.toggle_camera(cx))
            .expect("window open");
        assert_eq!(camera(cx), Some(true));
        window
            .update(cx, |snak, _, cx| snak.toggle_camera(cx))
            .expect("window open");
        assert_eq!(camera(cx), Some(false));
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn my_own_picture_shows_while_the_camera_is_on(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, _, cx| snak.start_call(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| call(snak).is_some_and(|c| c.2)));
        let self_view = |snak: &Snak| {
            snak.active_call
                .as_ref()
                .is_some_and(|c| c.self_view.is_some())
        };
        assert!(
            !window
                .read_with(cx, |snak, _| self_view(snak))
                .expect("window open")
        );
        window
            .update(cx, |snak, _, cx| snak.toggle_camera(cx))
            .expect("window open");
        assert!(wait_for(cx, window, self_view));
        window
            .update(cx, |snak, _, cx| snak.toggle_camera(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| !self_view(snak)));
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn hanging_up_a_video_call_clears_the_picture(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, _, cx| snak.start_call(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| video_shown(snak).is_some()));
        window
            .update(cx, |snak, _, cx| snak.hang_up(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| snak.active_call.is_none()));
        std::thread::sleep(Duration::from_millis(200));
        cx.run_until_parked();
        let still_none = window
            .read_with(cx, |snak, _| snak.active_call.is_none())
            .expect("window open");
        assert!(still_none);
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn a_placed_call_connects_and_can_be_muted(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, _, cx| snak.start_call(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| call(snak).is_some_and(
            |(id, with, connected, _)| id.is_some() && with == "Maja Holm" && connected
        )));
        window
            .update(cx, |snak, _, cx| snak.toggle_mute(cx))
            .expect("window open");
        assert!(wait_for(cx, window, |snak| call(snak).is_some_and(|c| c.3)));
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn the_sound_test_command_places_a_call_that_connects(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        let offered = window
            .read_with(cx, |snak, _| snak.offers_sound_test())
            .expect("window open");
        assert!(offered);
        window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(crate::SoundTestCall), cx);
            })
            .expect("window open");
        assert!(wait_for(cx, window, |snak| call(snak).is_some_and(
            |(id, with, connected, _)| id.is_some() && with == "Sound test" && connected
        )));
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn a_group_call_is_handed_to_teams_even_where_snak_answers(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        window
            .update(cx, |snak, _, cx| {
                assert!(snak.answers_in_app());
                snak.ring(super::CallId("group".into()), "Team".into(), true, cx);
                assert!(!snak.ringing_answers_here());
                snak.answer_call(cx);
                assert!(snak.active_call.is_none());
                assert!(snak.ringing.is_none());
                snak.ring(super::CallId("one".into()), "Maja Holm".into(), false, cx);
                assert!(snak.ringing_answers_here());
            })
            .expect("window open");
    }

    #[cfg(feature = "calls")]
    #[gpui_kit::test]
    fn a_second_ring_cannot_be_answered_during_a_call(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        open(cx, window, "dm-maja");
        window
            .update(cx, |snak, _, cx| snak.start_call(cx))
            .expect("window open");
        window
            .update(cx, |snak, _, cx| {
                snak.ring(
                    super::CallId("second".into()),
                    "Jonas Berg".into(),
                    false,
                    cx,
                );
                snak.answer_call(cx);
                assert!(call(snak).is_some_and(|(id, ..)| id.as_deref() != Some("second")));
            })
            .expect("window open");
    }

    #[gpui_kit::test]
    fn demo_signs_in_and_lists_its_conversations(cx: &mut TestAppContext) {
        let window = signed_in(cx);
        let titles: Vec<String> = window
            .read_with(cx, |snak, _| {
                snak.conversations.iter().map(|c| c.title.clone()).collect()
            })
            .unwrap_or_default();
        assert!(titles.iter().any(|t| t == "Maja Holm"), "{titles:?}");
    }
}
