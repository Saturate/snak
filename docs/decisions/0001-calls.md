# 0001: Where calling code lives, and the one place `unsafe` is allowed

Status: accepted

## Context

Calls (#28) are high priority: Microsoft retired its Linux desktop client in 2022, so Linux users mostly run Teams in a browser, and a native client with calls would replace that. The reference implementation is [ost](https://github.com/eisbaw/ost) (MIT, Rust): about 420 KB of calling code covering SDP, RTP and RTCP, SRTP, ICE, TURN, Teams' call signalling, and audio and video devices. ost has had no push since April 2026, so whatever we port, we maintain.

Two existing rules shape the choice. Chat never depends on anything Teams-specific beyond `snak-teams`, and `snak-app` talks to backends only through `snak-chat` traits (checked by `scripts/check.sh`). And `unsafe_code` is forbidden in every crate (`[workspace.lints]`).

Most of calling needs no `unsafe` in our code: `cpal` (audio), `openh264` (video codec) and `v4l` (Linux camera) have safe APIs, and the protocol code is plain Rust. The exception is the macOS camera: AVFoundation through `objc2` bindings, where many calls are `unsafe fn`.

A capture of today's web client (#28, 2026-12-04) matches ost's signalling endpoints but sends SDP as `application/sdp-ngc-1.0` where ost sends `application/sdp`, so the signalling layer is the part most likely to change under us.

## Decision

1. **`snak-calls`** holds the media stack: SDP, RTP and RTCP, SRTP, ICE and TURN, audio and video encode and decode, and the call state machine. It knows nothing about Teams accounts or tokens and depends on no other crate in the workspace. It is GPL-3.0-or-later; ported ost files keep ost's MIT notice.
2. **Teams call signalling** (`epconv`, media negotiation, the conversation broker, the `NextGenCalling` Trouter registration) lives in `snak-teams`, behind a `calls` feature, and drives `snak-calls`. Anything that needs a Teams token is here.
3. **`snak-chat`** gets a backend-neutral calling trait (place, answer, decline, hang up, mute, call events) with default bodies, so `snak-demo` keeps compiling. `snak-app` uses only that trait, and only `main.rs` knows which backend calls.
4. **A `calls` cargo feature** in `snak-app` builds in the media stack, off by default until answering a 1:1 audio call works (#66). Ringing and the hand-off to Teams (#58) don't need it and ship without the feature.
5. **`unsafe` stays forbidden everywhere except `snak-devices`**, a small crate holding only platform device bindings that have no safe API (the macOS camera first). It does not inherit `[workspace.lints]`; its own table sets `unsafe_code = "deny"` and `clippy::undocumented_unsafe_blocks = "deny"`, so each use needs a local `#[allow(unsafe_code, reason = "...")]` and a `// SAFETY:` line clippy checks. Only `snak-calls` may depend on it. A safe crate that covers the need always wins over adding code here.

`scripts/check.sh` enforces 1, 2 and 5 once #60 adds the crates: `snak-calls` depends on no workspace crate except `snak-devices`, only `snak-teams` depends on `snak-calls`, and only `snak-calls` depends on `snak-devices`.

## Consequences

- Media code can be tested without an account: SDP, SRTP and RTP tests run on fixed vectors, and a loopback call between two `snak-calls` instances needs no Teams at all.
- When Teams changes its signalling, the change stays inside `snak-teams`; the media stack and the UI don't move.
- Building without `calls` keeps today's binary size and dependency set, so chat-only users and CI jobs that skip calls pay nothing.
- `unsafe` is reviewable in one place, and `cargo geiger` or a grep over one crate answers "where is the unsafe code".
- The cost is a trait boundary between `snak-teams` and `snak-calls` that ost doesn't have, so ported signalling code needs reshaping, not just copying.

Revisit if Teams' media stack turns out to need Microsoft-specific transport that can't be kept apart from signalling, or if a second backend never appears and the trait in `snak-chat` only adds indirection.
