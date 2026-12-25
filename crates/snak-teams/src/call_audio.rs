// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A call's microphone: opened on the first unmute rather than when the
//! call connects, kept open after that, and replaced by a fallback source
//! when it can't be opened or is lost. A later unmute tries again, a few
//! times per call. Choosing another microphone mid-call reopens it.

use std::sync::{Arc, Mutex, MutexGuard};

use snak_calls::devices::{Microphone, Speaker};
use snak_calls::media::{AudioSink, AudioSource};
use tokio::sync::oneshot;

/// A microphone that can stop for good, such as one unplugged and not
/// reopened.
pub(crate) trait LiveSource: AudioSource {
    fn is_lost(&self) -> bool;
}

impl LiveSource for Microphone {
    fn is_lost(&self) -> bool {
        Microphone::is_lost(self)
    }
}

/// Whichever microphone the call opened: the system's, or a test's.
pub(crate) type AnyMicrophone = Box<dyn LiveSource>;

impl AudioSource for AnyMicrophone {
    fn next_frame(&mut self) -> Option<Vec<i16>> {
        (**self).next_frame()
    }
}

impl LiveSource for AnyMicrophone {
    fn is_lost(&self) -> bool {
        (**self).is_lost()
    }
}

/// A speaker that can stop for good, such as one unplugged.
pub(crate) trait LiveSink: AudioSink {
    fn is_lost(&self) -> bool;
}

impl LiveSink for Speaker {
    fn is_lost(&self) -> bool {
        Speaker::is_lost(self)
    }
}

/// How many times one call tries to open its microphone.
const MAX_OPENS: u32 = 3;

enum State<M> {
    Closed,
    Opening,
    Open(M),
    Failed,
}

struct Slot<M> {
    state: State<M>,
    opens: u32,
    /// Grows with every open, so an open that finishes after a newer one
    /// started is thrown away.
    generation: u64,
}

/// Where the call's microphone lives once it is open. Clones share it.
pub(crate) struct MicSlot<M = AnyMicrophone>(Arc<Mutex<Slot<M>>>);

impl<M> Default for MicSlot<M> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Slot {
            state: State::Closed,
            opens: 0,
            generation: 0,
        })))
    }
}

impl<M> Clone for MicSlot<M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<M: LiveSource> MicSlot<M> {
    /// Opens the microphone off the runtime unless it is open or opening,
    /// or this call has used up its attempts. Needs a tokio runtime.
    pub(crate) fn ensure_open(&self, open: impl FnOnce() -> Result<M, String> + Send + 'static) {
        let generation = {
            let mut slot = lock(&self.0);
            let may_open = match slot.state {
                State::Closed => true,
                State::Failed => slot.opens < MAX_OPENS,
                State::Opening | State::Open(_) => false,
            };
            if !may_open {
                return;
            }
            slot.state = State::Opening;
            slot.opens += 1;
            slot.generation += 1;
            slot.generation
        };
        self.open_off_runtime(generation, open, |opened, _| opened.ok().map(State::Open));
    }

    /// Swaps in another microphone, for a device chosen mid-call. One that
    /// was never opened stays closed: the next unmute opens the new choice,
    /// and `None` comes back. Otherwise the old one keeps sending until the
    /// new one is open, and stays when it fails; the answer says which.
    /// An open overtaken by a newer one answers `Ok`. Needs a tokio runtime.
    pub(crate) fn reopen(
        &self,
        open: impl FnOnce() -> Result<M, String> + Send + 'static,
    ) -> Option<oneshot::Receiver<Result<(), String>>> {
        let generation = {
            let mut slot = lock(&self.0);
            if matches!(slot.state, State::Closed) {
                return None;
            }
            slot.opens = 1;
            slot.generation += 1;
            slot.generation
        };
        let (reply, answer) = oneshot::channel();
        self.open_off_runtime(generation, open, move |opened, current| {
            let (state, result) = match opened {
                Ok(microphone) => (Some(State::Open(microphone)), Ok(())),
                Err(_) if !current => (None, Ok(())),
                Err(error) => (None, Err(error)),
            };
            let _ = reply.send(result);
            state
        });
        Some(answer)
    }

    /// Runs `open` on a blocking thread, then `settle` with what it gave
    /// and whether it is still the newest open. For the newest, `settle`
    /// says what the slot holds now (`None` keeps an open microphone, or
    /// marks the slot failed); an older one's answer is dropped. What the
    /// slot let go of is dropped off the lock.
    fn open_off_runtime(
        &self,
        generation: u64,
        open: impl FnOnce() -> Result<M, String> + Send + 'static,
        settle: impl FnOnce(Result<M, String>, bool) -> Option<State<M>> + Send + 'static,
    ) {
        let slot = Arc::downgrade(&self.0);
        tokio::task::spawn_blocking(move || {
            let opened = open();
            match &opened {
                Ok(_) => tracing::debug!("call: microphone open"),
                Err(error) => tracing::debug!(%error, "call: no microphone"),
            }
            let Some(slot) = slot.upgrade() else {
                return;
            };
            let gone = {
                let mut slot = lock(&slot);
                if slot.generation != generation {
                    drop(slot);
                    drop(settle(Err("overtaken".into()), false));
                    drop(opened);
                    return;
                }
                match settle(opened, true) {
                    Some(state) => Some(std::mem::replace(&mut slot.state, state)),
                    None if matches!(slot.state, State::Open(_)) => None,
                    None => Some(std::mem::replace(&mut slot.state, State::Failed)),
                }
            };
            drop(gone);
        });
    }

    #[cfg(test)]
    fn is_open(&self) -> bool {
        matches!(lock(&self.0).state, State::Open(_))
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        matches!(lock(&self.0).state, State::Closed)
    }
}

/// What the call sends: the microphone once open, nothing before that,
/// and `fallback` when it could not be opened or was lost.
pub(crate) struct CallSource<M = AnyMicrophone> {
    pub(crate) microphone: MicSlot<M>,
    pub(crate) fallback: Box<dyn AudioSource>,
}

impl<M: LiveSource> AudioSource for CallSource<M> {
    fn next_frame(&mut self) -> Option<Vec<i16>> {
        let mut slot = lock(&self.microphone.0);
        if let State::Open(microphone) = &slot.state
            && microphone.is_lost()
        {
            tracing::warn!("call: microphone lost; sending the fallback");
            slot.state = State::Failed;
        }
        match &mut slot.state {
            State::Open(microphone) => microphone.next_frame(),
            State::Failed => {
                drop(slot);
                self.fallback.next_frame()
            }
            State::Closed | State::Opening => None,
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use snak_calls::media::ToneSource;

    use super::*;

    const SPOKEN: [i16; 160] = [7; 160];

    #[derive(Default)]
    struct FakeMic {
        lost: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for FakeMic {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl AudioSource for FakeMic {
        fn next_frame(&mut self) -> Option<Vec<i16>> {
            Some(SPOKEN.to_vec())
        }
    }

    impl LiveSource for FakeMic {
        fn is_lost(&self) -> bool {
            self.lost.load(Ordering::Relaxed)
        }
    }

    async fn eventually(what: &str, check: impl Fn() -> bool) {
        for _ in 0..400 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    async fn settle(slot: &MicSlot<FakeMic>) {
        eventually("the open", || {
            !matches!(lock(&slot.0).state, State::Opening)
        })
        .await;
    }

    fn source(slot: &MicSlot<FakeMic>) -> CallSource<FakeMic> {
        CallSource {
            microphone: slot.clone(),
            fallback: Box::new(ToneSource::default()),
        }
    }

    #[tokio::test]
    async fn nothing_is_sent_before_the_microphone_opens() {
        let slot = MicSlot::<FakeMic>::default();
        assert_eq!(source(&slot).next_frame(), None);
    }

    #[tokio::test]
    async fn the_microphone_opens_once_however_often_it_is_asked() {
        let slot = MicSlot::default();
        let opens = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let opens = opens.clone();
            slot.ensure_open(move || {
                opens.fetch_add(1, Ordering::SeqCst);
                Ok(FakeMic::default())
            });
        }
        settle(&slot).await;
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(slot.is_open());
        assert_eq!(source(&slot).next_frame(), Some(SPOKEN.to_vec()));
    }

    #[tokio::test]
    async fn a_microphone_that_cannot_open_gives_way_to_the_fallback() {
        let slot = MicSlot::<FakeMic>::default();
        slot.ensure_open(|| Err("no microphone".into()));
        settle(&slot).await;
        let frame = source(&slot).next_frame().expect("a tone frame");
        assert_ne!(frame, SPOKEN.to_vec());
    }

    #[tokio::test]
    async fn a_failed_open_is_retried_on_a_later_unmute_a_few_times() {
        let slot = MicSlot::<FakeMic>::default();
        let opens = Arc::new(AtomicUsize::new(0));
        for _ in 0..MAX_OPENS + 2 {
            let counter = opens.clone();
            slot.ensure_open(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Err("no microphone".into())
            });
            settle(&slot).await;
        }
        assert_eq!(opens.load(Ordering::SeqCst), MAX_OPENS as usize);
    }

    #[tokio::test]
    async fn a_microphone_that_fails_once_opens_on_the_next_unmute() {
        let slot = MicSlot::<FakeMic>::default();
        slot.ensure_open(|| Err("busy".into()));
        settle(&slot).await;
        slot.ensure_open(|| Ok(FakeMic::default()));
        settle(&slot).await;
        assert!(slot.is_open());
    }

    #[tokio::test]
    async fn a_lost_microphone_is_closed_and_gives_way_to_the_fallback() {
        let slot = MicSlot::default();
        let mic = FakeMic::default();
        let (lost, dropped) = (mic.lost.clone(), mic.dropped.clone());
        slot.ensure_open(move || Ok(mic));
        settle(&slot).await;
        let mut source = source(&slot);
        assert_eq!(source.next_frame(), Some(SPOKEN.to_vec()));
        lost.store(true, Ordering::Relaxed);
        let frame = source.next_frame().expect("a tone frame");
        assert_ne!(frame, SPOKEN.to_vec());
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn choosing_another_microphone_replaces_the_open_one() {
        let slot = MicSlot::default();
        let first = FakeMic::default();
        let dropped = first.dropped.clone();
        slot.ensure_open(move || Ok(first));
        settle(&slot).await;
        let reopened = Arc::new(AtomicUsize::new(0));
        let counter = reopened.clone();
        let answer = slot
            .reopen(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(FakeMic::default())
            })
            .expect("an open microphone is reopened");
        assert_eq!(answer.await, Ok(Ok(())));
        assert!(slot.is_open());
        eventually("the old microphone to close", || {
            dropped.load(Ordering::SeqCst)
        })
        .await;
        assert_eq!(reopened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn choosing_a_microphone_before_the_first_unmute_opens_nothing() {
        let slot = MicSlot::<FakeMic>::default();
        assert!(slot.reopen(|| Ok(FakeMic::default())).is_none());
        assert!(slot.is_closed());
    }

    #[tokio::test]
    async fn a_microphone_that_fails_to_reopen_leaves_the_old_one_sending() {
        let slot = MicSlot::default();
        let old = FakeMic::default();
        let dropped = old.dropped.clone();
        slot.ensure_open(move || Ok(old));
        settle(&slot).await;
        let answer = slot.reopen(|| Err("busy".into())).expect("reopened");
        assert_eq!(answer.await, Ok(Err("busy".to_string())));
        assert!(slot.is_open());
        assert!(!dropped.load(Ordering::SeqCst));
        assert_eq!(source(&slot).next_frame(), Some(SPOKEN.to_vec()));
    }

    #[tokio::test]
    async fn a_slow_open_overtaken_by_a_newer_choice_is_thrown_away() {
        let slot = MicSlot::default();
        let slow = FakeMic::default();
        let slow_dropped = slow.dropped.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        slot.ensure_open(move || {
            let _ = wait.recv();
            Ok(slow)
        });
        let newer = FakeMic::default();
        let newer_dropped = newer.dropped.clone();
        let _ = slot.reopen(move || Ok(newer));
        settle(&slot).await;
        let _ = release.send(());
        eventually("the slow microphone to close", || {
            slow_dropped.load(Ordering::SeqCst)
        })
        .await;
        assert!(slot.is_open());
        assert!(!newer_dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_microphone_that_failed_every_time_can_be_chosen_again() {
        let slot = MicSlot::<FakeMic>::default();
        for _ in 0..MAX_OPENS {
            slot.ensure_open(|| Err("busy".into()));
            settle(&slot).await;
        }
        let answer = slot.reopen(|| Ok(FakeMic::default())).expect("reopened");
        assert_eq!(answer.await, Ok(Ok(())));
        assert!(slot.is_open());
    }

    #[tokio::test]
    async fn a_microphone_that_opens_after_the_call_ended_is_closed() {
        let slot = MicSlot::default();
        let mic = FakeMic::default();
        let dropped = mic.dropped.clone();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        slot.ensure_open(move || {
            let _ = wait.recv();
            Ok(mic)
        });
        drop(slot);
        let _ = release.send(());
        eventually("the microphone to close", || dropped.load(Ordering::SeqCst)).await;
    }
}
