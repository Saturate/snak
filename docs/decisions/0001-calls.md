# 0001: Where calling code lives, and the one place `unsafe` is allowed

Status: accepted

## Context

Calls (#28) are high priority: Microsoft retired its Linux desktop client in 2022, so Linux users mostly run Teams in a browser, and a native client with calls would replace that. The reference implementation is [ost](https://github.com/eisbaw/ost) (MIT, Rust): about 420 KB of calling code covering SDP, RTP and RTCP, SRTP, ICE, TURN, Teams' call signalling, and audio and video devices. ost has had no push since April 2026, so whatever we port, we maintain.

Two existing rules shape the choice. Chat never depends on anything Teams-specific beyond `snak-teams`, and `snak-app` talks to backends only through `snak-chat` traits (checked by `scripts/check.sh`). And `unsafe_code` is forbidden in every crate (`[workspace.lints]`).

Most of calling needs no `unsafe` in our code: `cpal` (audio), `openh264` (video codec) and `v4l` (Linux camera) have safe APIs, and the protocol code is plain Rust. The exception is the macOS camera: AVFoundation through `objc2` bindings, where many calls are `unsafe fn`.

A capture of today's web client (#28, 2026-12-04) matches ost's signalling endpoints but sends SDP as `application/sdp-ngc-1.0` where ost sends `application/sdp`, so the signalling layer is the part most likely to change under us.

## Decision

1. **The media stack is four crates that know nothing about Teams**, so another client can reuse any layer of it (split 2026-12-25):
   - `snak-rtp`: RTP, RTCP, SRTP and H.264 RTP payloading. Pure functions over bytes.
   - `snak-ice`: STUN, ICE and TURN over tokio UDP.
   - `snak-media`: the audio and video source and sink traits, devices, resampling, codecs and audio processing. Depends on `snak-rtp`.
   - `snak-calls`: SDP and the running media session. Depends on the other three and re-exports them under their old paths.

   None depends on any other workspace crate. They are GPL-3.0-or-later; ported ost files keep ost's MIT notice.
2. **Teams call signalling** (`epconv`, media negotiation, the conversation broker, the `NextGenCalling` Trouter registration) lives in `snak-teams`, behind a `calls` feature, and drives `snak-calls`. Anything that needs a Teams token is here.
3. **`snak-chat`** gets a backend-neutral calling trait (place, answer, decline, hang up, mute, call events) with default bodies, so `snak-demo` keeps compiling. `snak-app` uses only that trait, and only `main.rs` knows which backend calls.
4. **A `calls` cargo feature** in `snak-app` builds in the media stack, off by default until answering a 1:1 audio call works (#66). Ringing and the hand-off to Teams (#58) don't need it and ship without the feature.
5. **`unsafe` stays forbidden everywhere.** The camera comes from `nokhwa`, which wraps AVFoundation, V4L2 and Media Foundation behind a safe API, so the planned `snak-devices` crate for our own platform bindings isn't needed. If a device ever has no safe crate, that crate comes back as written in the first version of this record: its own lint table, `// SAFETY:` lines, and only `snak-media` may depend on it.

`scripts/check.sh` enforces 1 and 2: only `snak-teams` depends on `snak-calls`, `snak-calls` depends only on `snak-rtp`, `snak-ice` and `snak-media`, `snak-media` only on `snak-rtp`, and `snak-app` on none of them.

## DTLS-SRTP (2026-12-25)

A capture of the web client (2026-12-04) shows Teams keying calls with DTLS-SRTP only: every offer carries `a=fingerprint:sha-256` and `a=setup:passive`, and none an `a=crypto` line. SDES alone would leave real calls without media.

- **`dimpl` 0.10 runs the handshake**, in `snak-calls` (the `dtls` module), the lowest crate that has both the SDP and the media path. It is sans-IO, `forbid(unsafe_code)`, MIT OR Apache-2.0, and built with its pure-Rust `rust-crypto` provider and `rcgen`, so no C toolchain is needed. The cost is about 60 more crates in a `calls` build, all pure Rust.
- **Each call makes its own ECDSA P-256 certificate.** `dimpl` signs and verifies only ECDSA (P-256, P-384); a far end with an RSA certificate fails the handshake. Teams' certificate type isn't known yet.
- **The media session demultiplexes by first byte** (RFC 7983): DTLS records go to a per-path driver, which feeds `dimpl`'s timers and retransmits, checks the far end's certificate against its SDP fingerprint, and installs `SRTP_AES128_CM_HMAC_SHA1_80` keys, the only profile `snak-rtp` speaks. Nothing is sent on a stream before its keys are agreed.
- **SDES stays.** Our offers carry both an `a=crypto` line and a fingerprint; answers take SDES when both sides have a key and DTLS otherwise. Acceptances say `setup:active`, as the web client's do; placed calls say `actpass`.
- **Renegotiation keeps the association** when the fingerprint and our role are unchanged, and runs a new handshake on the same path, under the old keys until it finishes, when they change. Each handshake has a generation: only the newest keys the path or reports, and records that came for an older one are dropped. A failed handshake drops the path's keys, so nothing goes out under keys a superseded handshake left. The call watches each stream's keys from connect to hang-up, whichever offer started the handshake that fails: audio's failure ends the call, video's leaves video dark (answers refuse it from then on) and audio goes on. A handshake gets 20 s to give keys, retries included, timed by Snak since `dimpl`'s own timer only starts once a server hears a ClientHello; that is under the 30 s a call waits for its keys, and a timeout isn't retried. So a renegotiation handshake that stalls now ends the call after 20 s, where before audio went on under the old keys.
- **A stalled renegotiation ends the call instead of falling back to the old keys.** Media already runs under the old keys while the new handshake runs, so a stall costs nothing for its first 20 s. Keeping them after the handshake gives up was weighed and turned down. A new fingerprint means the signalling replaced the endpoint that holds the old keys, and going on under them keeps sending audio that endpoint can read for as long as the stall lasts. Anyone on the path who drops the new handshake's records decides how long that is; the timeout caps it at 20 s. The old keys give that attacker nothing to read or inject, since they never left the two ends, and ending the call gives them no denial of service that dropping all media wouldn't. And when the far end has really moved to the new keys, the old ones carry nothing, so the call would sit silent instead of ending.
- **Call pushes act in the order Teams sent them.** The push loop hands each call signal to `CallControl::on_signal`, and each stopped ring to `on_call_stopped`, which apply their effect on the call before the next push is read: an end takes the call at once, and an offer takes its generation and its place among the call's answers. Answer posts, connects and ICE restarts run in the background behind that and find the call gone if a later push ended it, so a slow answer or handshake never holds up an end. The end of a call aborts a connect still under way, so it never starts media for a call that is over and drops any device it was opening. Spawning a task per signal let two quick offers swap generations, so the older offer won (#113).
- **Video given up on audio's socket stays dark.** When video shares audio's path, audio's handshake keys both; once video is given up, audio's later handshakes no longer key it, and a renegotiation can't ask for it back.
- **A stream keeps its kind of keys.** Once a stream runs on SDES or DTLS, answers only use that kind; a renegotiation that offers only the other ends the call (log `kind = keys-switched`), as the media path can't switch. Video goes dark instead.
- **A forged record is retried once, and that only helps on one side.** `dimpl` treats any handshake error as fatal, and an unauthenticated plaintext alert from the far end's address is one. A protocol failure before keys starts the association over once. A client that starts over first waits 500 ms, dropping what arrives, as `dimpl` clients take one cookie only and it is bound to the ClientHello it answered; as server, a ClientHello with a new random means the client started over, and the server does too, using up the same retry. Tests show the client side recovering. The server side doesn't when the alert lands after the client's cookie flight: the client never sends a new ClientHello, so the handshake times out and the call ends. A failed fingerprint check is never retried.

## Consequences

- Media code can be tested without an account: SDP, SRTP and RTP tests run on fixed vectors, and a loopback call between two media sessions needs no Teams at all.
- When Teams changes its signalling, the change stays inside `snak-teams`; the media stack and the UI don't move.
- Building without `calls` keeps today's binary size and dependency set, so chat-only users and CI jobs that skip calls pay nothing.
- The camera (`snak-media`'s `camera` feature) opens only when the user turns it on, and only joins a call whose answer took video. Adding video to an audio-only call needs a new offer and answer (renegotiation), which isn't built; with video on (`SNAK_CALL_VIDEO`), Snak accepts every call with a video m-line, as the web client does, so an answered audio call can take the camera later. With video off the acceptance carries the m-line refused (port 0).
- The cost is a trait boundary between `snak-teams` and `snak-calls` that ost doesn't have, so ported signalling code needs reshaping, not just copying.

Revisit if Teams' media stack turns out to need Microsoft-specific transport that can't be kept apart from signalling, or if a second backend never appears and the trait in `snak-chat` only adds indirection.
