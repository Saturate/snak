# 0002: A debug-only control endpoint and its own MCP server

Status: accepted

## Context

Agents can build Snak but couldn't see or drive it (#44): UI work was checked by guessing or by `scripts/screenshot.sh`, which only shows the window as it opens. `snak-mcp` exists, but it serves the user's Teams data, not the app's internals, and runs as `snak --stdio` with no window. GPUI keeps no element tree an app can read back, and only draws a window that has focus. The rule against new dependencies means no HTTP server crate: none is a direct workspace dependency.

## Decision

1. **A `devtools` cargo feature in `snak-app`, off by default.** A release build with it is a compile error, `scripts/bundle.sh` and the release workflow build without it, so it never ships.
2. **It runs with `--demo` only**, unless `SNAK_DEVTOOLS_ALLOW_ACCOUNT=1` is set. With a real account the endpoint is read-only and text-free: `app_state`, `view_tree`, `tail_log` and `actions` answer with ids, flags and counts (a section key becomes its position), never titles, names or typed text; `dispatch_action` and `screenshot` are refused, since opening a conversation marks it read, the view toggles rewrite prefs, and a screenshot shows message text and names.
3. **The endpoint** listens on `127.0.0.1` on a random port, on its own thread with a current-thread tokio runtime. Each run makes a 32-byte token from `/dev/urandom`. Every request needs `Authorization: Bearer <token>`, compared in constant time. Requests with an `Origin` header are refused and no CORS headers are sent, so a web page can't reach it. Heads are capped at 8 KiB, bodies at 64 KiB, reads and writes at 5 s, and 16 connections are answered at once.
4. **The protocol** is one HTTP/1.1 request per connection: `POST /v1/<command>` with a JSON body, answered with `{"result": ...}` or `{"error": "..."}`, an HTTP status and an `X-Snak-Pid` header. Commands: `app_state`, `view_tree`, `screenshot`, `tail_log` (`lines`), `actions`, `dispatch_action` (`action`, `conversation_id`). Requests that need the UI cross to the GPUI thread over a channel.
5. **Discovery**: `~/Library/Logs/Snak/devtools/<pid>.json` (port, token, pid, demo, version), mode 0600 in a 0700 folder, removed when the app quits. A killed instance leaves its file; `snak-devtools` removes files whose pid no longer runs a binary named `snak` (`ps -o comm=`), and refuses an answer whose `X-Snak-Pid` differs from the file's pid.
6. **`dispatch_action` runs in the demo only, and takes only an allow-list** (`crates/snak-app/src/devtools/actions.rs`): navigation, panels, the palette, dialogs and opening a conversation. Nothing that sends, edits, signs out, quits, calls or writes the shared settings file. Actions bound to GPUI and `screenshot` bring the window to the front first, since GPUI dispatches through the last drawn frame.
7. **`view_tree` is built from Snak's own state**, mirroring what `render` draws, since GPUI offers no tree to read.
8. **`screenshot`** finds the window id with `scripts/window.swift` (built into the binary) and runs `screencapture -l`, as `scripts/screenshot.sh` does, off the loop that answers other commands. `snak-devtools` reads only `<pid>-screenshot.png` in the discovery folder. Demo only, macOS only.
9. **`snak-devtools` is its own crate and binary**, on `rmcp` like `snak-mcp`. It depends on no workspace crate and talks to the app over the endpoint only; `snak-app` never depends on it. `scripts/check.sh` enforces both.

## Consequences

Agents can check UI work against a running demo without a person. The discovery path and the protocol are a contract between two crates that share no code, so a change to one needs the other. The endpoint brings Snak to the front when it acts, which takes focus from whatever the person is doing. One screenshot runs at a time; a second gets 409, since both would write the same file.

Accepted risk: the `X-Snak-Pid` and `ps` name checks stop accidental pid reuse, not a local attacker who takes the same pid and the old port after a crash. The screenshot path check blocks file reads, so what is left is forged JSON reaching the agent. A handshake that proves the token would need a hash crate, which isn't worth it for a debug-only demo tool.

Revisit if GPUI gains a readable element tree, or if an HTTP server crate becomes a workspace dependency anyway.
