# Snak for coding agents

Rules for any coding agent working in this repo (Claude Code, Codex, Cursor, Copilot, Gemini CLI, Aider). People read CONTRIBUTING.md; this file is the same rules plus what agents get wrong. Skills in `.claude/skills/` are plain Markdown: agents without skill support read them as docs.

## Commands

| What | Command |
|---|---|
| Gate before saying "done" (CI's lint job runs it with `--no-test`; there the changeset steps skip and `changeset-check.yml` covers them) | `scripts/check.sh` (`--no-test` to skip tests) |
| Run against the demo workspace, no account | `cargo run -p snak-app -- --demo` |
| Still demo, opened on a conversation, fixed size | `SNAK_DEMO_STILL=1 SNAK_OPEN=eng-backend SNAK_WINDOW_SIZE=1024x704 cargo run -p snak-app -- --demo` |
| Whole calls end to end without an account: a fake Teams on loopback and a real media session as the far end | `cargo test -p snak-teams --features calls` (`crates/snak-teams/src/call_control/e2e.rs`) |
| Demo that rings, for call UI work | `SNAK_DEMO_CALL=5 cargo run -p snak-app -- --demo`: Maja calls 5 s after start and stops ringing 30 s later |
| Demo already in a call, camera on | `SNAK_DEMO_CALL_ACTIVE=1 SNAK_DEMO_CAMERA=1 cargo run -p snak-app --features calls -- --demo` |
| Screenshot of the demo | `scripts/screenshot.sh [conversation] [WxH] [out.png]`; demo conversations: `eng-backend`, `eng-general`, `eng-releases`, `dm-maja`, `dm-jonas`, or `timeline`; `SNAK_DEMO_DRAFT=":thu"` types into its composer (`\n` for a new line), `SNAK_DEMO_EMOJI_PICKER=1` opens the emoji picker |
| App bundle | `scripts/bundle.sh [--release] [--open]` |
| Logs | `~/Library/Logs/Snak/snak.log`; `SNAK_LOG=debug` or `SNAK_LOG=snak_teams=trace` |
| Capture incoming-call pushes (#56), real account only, ask first | `SNAK_CALL_PUSH=1 SNAK_CALL_DUMP=<abs dir> SNAK_LOG=snak_teams=debug`; shapes go to the log as `call push`, full bodies to owner-only files in the dir, never into the repo |
| Offer video in Teams calls and send the camera once turned on (unproven live), real account only | `SNAK_CALL_VIDEO=1 cargo run -p snak-app --features calls` |
| MCP server over the user's Teams session | `snak --stdio` (`crates/snak-mcp`) |
| See and drive a running demo (state, view tree, screenshot, log, allow-listed actions) | `cargo run -p snak-app --features devtools -- --demo`, then the `snak-devtools` MCP server (`cargo run -p snak-devtools`); see `docs/decisions/0002-devtools-endpoint.md` |
| Open a bug report zip from "Report a bug" | `cargo run -p unpack-report -- <snak-report.zip> [out dir]`; the demo shows a canned log: `SNAK_DEMO_REPORT=1` opens the dialog at start |
| Changeset | `changesetter add --package default --bump patch\|minor -m "..."`; `--no-bump` for CI, tooling and docs |

The `crates/snak-teams/examples/` binaries (`probe`, `push`, `send`, `find-chat`, `images`, `shape`) talk to a real Teams account. Never run them unless the user asks.

## Architecture rules

`scripts/check.sh` enforces 1 to 3, 7 and 8.

1. `snak-chat` holds the backend-neutral model and the `ChatBackend` / `Connector` traits, and depends on no other crate here.
2. `snak-teams` and `snak-demo` depend only on `snak-chat`. Only `snak-app` and `snak-composer` depend on GPUI directly.
3. Inside `snak-app`, only `main.rs` names a backend crate. Everything else goes through the `snak-chat` traits.
4. New `ChatBackend` methods get a default body, so `snak-demo` keeps compiling and the demo stays usable for UI work.
5. `unsafe` is a compile error (`[workspace.lints]`). Ask before changing that.
6. `snak-teams` is MPL-2.0 and derived from Squads. Code copied from Squads goes there and nowhere else.
7. Calls: `snak-rtp`, `snak-ice`, `snak-media` and `snak-calls` hold the media and know nothing about Teams; only `snak-teams` depends on `snak-calls`, behind the `calls` feature (`cargo run -p snak-app --features calls`). See `docs/decisions/0001-calls.md`.
8. `snak-composer` (the Markdown compose box) depends on `gpui-kit` alone and knows nothing about chat or Teams. See `docs/decisions/0003-composer-crate.md`.

## Security

- Message HTML is written by other people. Anything that fetches, opens or renders from it goes through `classify_media_url` or `is_safe_link`.
- Never log tokens, message text or names. Logs get pasted into public issues.
- Tests, screenshots and agent runs use `--demo`. Never the user's account, settings or Keychain entry.

## Silent failures we have hit

| Symptom | Cause | What we do |
|---|---|---|
| Window opens but stays blank | GPUI only finishes drawing a window that has focus | `scripts/screenshot.sh` brings it to the front and checks |
| Keychain asks again after every build | Ad-hoc signing gives each build a new identity | `scripts/dev-cert.sh` once; `cargo run` signs through `.cargo/config.toml` |
| Link in rendered HTML isn't clickable | The renderer only treats real URLs as links | Use `snak://...`, never a bare `scheme:value` |
| Closed DMs vanish | Teams marks them hidden; dropping hidden chats loses them | Show them under "Hidden chats" |
| Malformed changeset passes the PR check, then breaks the release on `main` | The check only looks for a file | `changesetter status` parses them (CI and `scripts/check.sh`) |
| Trouter event fields | Payload shapes are guesses until checked against live traffic (#19) | Parse leniently; log unknown shapes at debug without message text |
| Upcoming section stays empty, or meeting cards show the wrong time | The calendar routes and their time format aren't checked against live traffic yet, call-event and calendar times without an offset are assumed UTC, and a failed fetch only logs | Check `SNAK_LOG=snak_teams=debug` for the calendar request's status; compare a card's time with Teams |

Add a row when you lose time to something the compiler didn't catch. Edit rows instead of adding near-duplicates.

## Workflow

- GitHub issues are the task list. One branch per issue (`feat/<slug>`, `fix/<slug>`), and the PR says `Closes #n`. Ideas beyond the issue go into a new issue, not into the PR.
- Ask before adding a dependency, changing a crate boundary, or touching release workflows.
- Conventional Commits (`feat(ui):`, `fix(teams):`). Every PR that changes behaviour adds a changeset written for users.
- Visible changes ship with before and after screenshots from the demo (see `.claude/skills/visual-review`). Never claim testing you didn't run.
- Decisions that shape how a system works (crate boundaries, data model, patterns others will copy) get a record in `docs/decisions/`. Read the ones touching your area first.
- Run the `tidy` skill on your diff before committing.

## Issues and labels

Every issue gets one type and one area, plus a priority when known:

- Type: `bug`, `feature`, `documentation`, `investigation`
- Area: `area:teams`, `area:ui`, `area:infra`, `area:testing`
- Priority: `P1` next, `P2` soon, `P3` later
- Author: `by:agent` or `by:human`

When an issue grows, edit its body so the spec stays in one place. Comments are for status.

## Saying who made it

Issues, PRs and comments an agent writes end with:

`Made by: <model> in <tool>, <steered by a person | on its own>`

for example `Made by: Claude Opus 5.5 in Claude Code, steered by a person`. Use the model you actually are; if you don't know, say so. Add the `by:agent` label if you can set labels.

## End of task

Report four things: what changed, how it was tested (commands you ran and their result), what is still rough, and what a person should check by hand.

## Keeping this file useful

Every session loads this file, so every line costs context. Edit existing lines instead of appending, delete rules that stopped being true, and keep detail in the docs it points to.
