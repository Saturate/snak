# Changelog

## 0.4.0 - 2026-12-29

Upcoming meetings: the sidebar lists your next meetings from your Teams calendar, with a Join button that opens the meeting in Teams. A meeting that starts in a conversation shows as a card with its title and time instead of a bare "Call" line, and gets a Join button when the same meeting is in your upcoming calendar. Join links only open when they are https links to Teams.

Answering a Teams call now follows the web client more closely: Snak attaches to the call while it rings, sends the same headers and media details, tells the call what the endpoint can do, and lays out video in its acceptance. This makes it more likely Teams accepts the answer.

Choose the microphone, speaker and camera for calls from a Devices menu in the call bar, the command palette or Settings, Calls. Switching mid-call reopens just that device, the choice is remembered by name, and a device that isn't plugged in falls back to the system default. Your self-view is now mirrored, like a mirror; the other side still sees you the right way round.

The sound test call now goes to Teams the way the Teams web client places it: the sound test bot joins once Teams has accepted the call, and the call is acknowledged the way Teams expects. Calls to a person changed too: the person is now invited in the request that starts the call, as the rusty-teams client does, instead of in a second request. No recording of the web client calling a person exists yet, so calling a person is still untested against Teams.

Report a bug from inside Snak: the command palette and the Snak menu open a dialog with the end of your log, with your home folder, ids, tokens, emails and the names Snak knows about taken out. Read and edit it, add a screenshot if you like, then save a zip to attach to a new GitHub issue. Nothing is sent for you.

Calls remove the echo of the other person's voice from your microphone and turn down steady background noise. The microphone only switches on once the call is answered and you are not muted. If a headset, microphone or speaker is unplugged during a call, Snak moves to the current default device instead of going quiet.

In video calls, Start video now sends your camera to the other side and shows a small preview of yourself. The camera only opens when you turn it on and closes when you stop video or hang up. Video in calls is still off unless Snak is built with calls and started with SNAK_CALL_VIDEO=1, and the camera can only join a call that was set up with video.

During a call, Snak now regularly tells Teams the call is still running, as the Teams web client does. When Teams moves the other side of a running call to a new network path or a new encryption key, Snak follows it and the call keeps playing, with your microphone, speaker and camera left as they were. Hanging up now ends the call the way the Teams web client does, and hanging up a call you placed before the other person answers stops it ringing on their side. The caller now sees that Snak is ringing, and pressing unmute while Snak is still answering no longer opens the microphone before the call is connected.

Snak can now answer one-on-one Teams calls itself, in a build with calls turned on: Answer on the ring banner connects the call with your microphone and speakers, and Decline turns it down. Group calls still have to be answered in Teams, and builds without calls hand every call to Teams as before. In a build with calls, calls ring in Snak without any extra setting.

Mention people with @: typing @ in the message box lists the people in the conversation, then matching people from your directory. Pick one with Enter, Tab or a click and they get a real Teams mention, so they are notified. A mention edits as one piece: Backspace removes the whole name. Mentions survive switching conversations and a failed send. Channels can't be mentioned yet.

Call renegotiations are now applied in the order Teams sent them, so two quick changes to a call can no longer leave it on the older one.

Answering a Teams call now speaks as the participant Teams named in the ring and tells the call whether you are muted, as the Teams web client does.

The message box formats Markdown as you type: **bold**, _italic_, ~~strike~~, `code`, code blocks, lists and links show styled while the characters stay editable, and messages are sent to Teams formatted. Enter inside an open code block adds a line instead of sending.

Calls can now agree their encryption keys in a DTLS handshake on the media path, which is how Teams sets up calls. Before, Snak could only use keys sent in the call setup and turned down calls that offered DTLS alone. The other side's certificate must match the fingerprint it announced, or the call ends without sending any audio. Calls that send keys in the call setup work as before.

Video that a call gave up no longer starts again when audio and video share one connection and audio's encryption keys are renewed.

Type `:` and a couple of letters in the composer to get emoji suggestions (arrow keys and Enter or Tab pick, Escape closes), or type a whole `:thumbsup:` to turn it into 👍. The 🙂 button next to the composer opens a searchable emoji picker, and the + in a message's toolbar uses the same picker to react with any emoji.

Cards from Workflows, bots and connectors show their text, facts and links instead of "Card - access it on https://go.skype.com/cards.unsupported".

## 0.3.0 - 2026-12-21

The timeline shows the newest messages at the top; scroll down for older ones, or press Newest to get back.

The timeline shows each message on one line with just the time, cuts long messages off at the window edge, says "Image" or "No text" for messages without text, and the title bar says Timeline or Threads when those are open.

The timeline can jump to a date, and the day you're reading stays pinned at the top while you scroll.

Add reactions from a message's hover toolbar (👍 ❤️ 😆 😮 😢 😠), and click a reaction under a message to add or remove your own. Your reactions are highlighted.

The timeline opens on the newest messages and loads older ones as you scroll down, instead of fetching everything at once. It remembers what it loaded, so coming back is instant, and only conversations with new messages are fetched again. Right-click a conversation or a team to hide it from the timeline.

Calls placed from Snak can show the other person's video. It is off until tried in a live call; set `SNAK_CALL_VIDEO=1` to offer video.

Calls placed from Snak (built with `--features calls`) use your microphone and speakers. Without a microphone, a sound test call falls back to a test tone.

The unread dot in the sidebar shows how many new messages are waiting, up to 20+.

## 0.2.0 - 2026-12-04

#### Images are cached on disk

Images load from a disk cache across restarts instead of downloading again. The cache is trimmed to 200 MB at sign-in (#21).

#### Desktop notifications for DMs and mentions

New messages in direct and group chats show a desktop notification, and channel messages do when they @mention you. Muted conversations and the one you are looking at stay quiet. Clicking a notification opens the conversation (#13).

#### Start a new direct message

New message (⌘N, or "New message…" in the command palette) finds anyone in your directory by name or email and opens your chat with them, starting one if there is none yet.

#### Message search and timeline

⌘F searches your messages through Microsoft Graph and clicking a result opens the conversation (#9). ⌘⇧T opens a timeline that merges the 20 most recent conversations by time, grouped by day (#35).

#### Edit your last message with Up

Pressing Up in an empty composer, main or thread, opens the edit dialog for the last message you sent (#7).

#### System events and cards in conversations

Joins, leaves and topic changes show as event lines instead of being hidden, and more call events show (missed, ended). Messages with adaptive cards show a [Card] placeholder until cards render (#16).

#### Missed messages show up after a push gap

When Teams reports it dropped push notifications, Snak now refetches the conversation list and the open conversation, so messages from the gap show up instead of waiting for the next poll.

#### Channel previews in All Unreads

Channels show their last message as a preview in All Unreads once their messages have loaded (#17).

#### Profile status no longer says "Available available"

The profile panel only shows what someone is doing when it adds something to their status, like "Busy, in a meeting".

#### Resizable sidebar and thread panel

Drag the edge of the sidebar or the thread and profile panel to resize it. Widths are saved, so they stay the same after a restart (#10).

#### Presence dots update again

Teams started rejecting presence subscriptions without a correlation header, so presence dots never changed after sign-in. Snak now sends it.

#### Clicking @mentions works

Clicking an @mention in a message now reaches the mention handler (#26).

#### Hover actions on messages

Hovering a message shows a toolbar with copy, reply in thread (channels), and edit and delete for your own messages. Delete asks first (#12).

#### Threads view and hidden chats

A Threads entry in the sidebar lists the channel threads you posted in or replied to, newest activity first (#14). Chats you hid in Teams appear in a collapsible "Hidden chats" group at the bottom of the sidebar and in jump-to (#33).

## 0.1.0 - 2026-10-22

#### First public release

A Slack-style desktop client for Microsoft Teams chat on GPUI Kit: one sidebar with collapsible team groups and your own sections, channel threads in a side panel, All unreads, ⌘K and a command palette, real-time updates over Trouter, images and GIFs, @mentions, Zed themes, a settings window, and login storage in the Keychain, 1Password or a file. Calls and meetings open in Teams.

#### Show presence dots and typing

Sidebar entries for direct chats get a colored dot from Teams'
availability push, and a "{name} is typing…" label appears above the
composer while someone is typing (#11).

#### Windows and Linux release builds

The release workflow now builds and uploads `Snak-windows-x64.zip` and `Snak-linux-x64.zip` next to the macOS bundles, plain binaries for now. CI builds both (so a missing system library or link error fails there, not mid-release), keeping both compiling between releases so the next version cuts with all three platforms in it.

On Windows and Linux, settings, the token file and logs still live under a macOS-style `~/Library/...` path in the home directory for now.

#### Profile panel on user names

Clicking a username opens a side panel with who they are: photo, display
name, job title, presence, mail address with a copy button and a Call
button, over the DM with that person. It opens from message senders in
channels and threads, and from @mentions. Escape closes it.

#### Trouter frame shapes at debug level, for fast debugging

Running with `SNAK_LOG=snak_teams=debug` now logs every Trouter frame's shape: resourceTypes with their field names (message text never included), unknown resourceTypes flagged as `UNKNOWN push resource type`, acks, the registrar responses and the socket.io handshake. `cargo run -p snak-teams --example push` runs the push channel against the stored login so a debug log can be captured and shared, and `ThreadActivity/...` markers are ignored rather than landing in the message path.

#### MCP server over stdio

`snak --stdio` runs the binary as an MCP server instead of the app, sharing the already signed-in Teams session (#36). It serves `list_conversations`, `read_messages`, `search_people`, `find_dm`, `start_dm`, `get_person`, `send_message`, `mark_read`, `get_settings` and `set_setting`, so an assistant can find a colleague and chat with them through Teams without Microsoft's global MCP server, and adjust the app's appearance settings. Sign-in settings can't be changed over MCP.

#### Image viewer

Clicking an image in a message opens it large over the window, like Teams and Slack do. Arrow keys or the buttons step through the other images in the same message, and Escape, Close or a click outside the image closes it. GIFs open too and play in the viewer; the GIF badge on the thumbnail still plays and pauses it in place.

#### List chats Teams marks hidden

Teams flags chats you closed as hidden, and the conversation list dropped
them, so 1:1 DMs went missing from the sidebar and could not be searched
or opened. They now list like any other chat, sorted by last activity
under Direct messages (#33).

#### Older messages load when you scroll up

Conversations now serve messages in pages with a cursor for the page before them, so scrolling up in the timeline brings in older history instead of stopping at whatever the first fetch loaded. Chats follow the `_metadata.backwardLink` Teams returns with each page (only when it points back at the chat service), channels page through `continuationToken`, and the demo backend pages 20 at a time over seeded backlog, so the behavior is testable offline.

#### Throttled requests retried

Requests Microsoft throttles with HTTP 429 now wait for the time it asks for and retry, instead of failing the action or leaving the sidebar empty.

#### Distrusted certificates rejected

TLS certificate checks pick up rustls-webpki 0.103.16 and webpki-root-certs 1.0.10, which stop trusting the distrusted emSign intermediates (RUSTSEC-2026-0382, RUSTSEC-2026-0383).
