// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A call's microphone: opened on the first unmute rather than when the
//! call connects, kept open after that, and replaced by a fallback source
//! when it can't be opened or is lost. A later unmute tries again, a few
//! times per call.

use std::sync::{Arc, Mutex, MutexGuard};

use snak_calls::devices::Microphone;
use snak_calls::media::AudioSource;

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
}

/// Where the call's microphone lives once it is open. Clones share it.
pub(crate) struct MicSlot<M = Microphone>(Arc<Mutex<Slot<M>>>);

impl<M> Default for MicSlot<M> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Slot {
            state: State::Closed,
            opens: 0,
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
        {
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
        }
        let slot = Arc::downgrade(&self.0);
        tokio::task::spawn_blocking(move || {
            let opened = open();
            let Some(slot) = slot.upgrade() else {
                return;
            };
            lock(&slot).state = match opened {
                Ok(microphone) => {
                    tracing::debug!("call: microphone open");
                    State::Open(microphone)
                }
                Err(error) => {
                    tracing::debug!(%error, "call: no microphone");
                    State::Failed
                }
            };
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
pub(crate) struct CallSource<M = Microphone> {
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
