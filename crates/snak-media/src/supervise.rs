//! Keeps a device stream alive on a thread of its own, and reopens it
//! when it fails (a headset unplugged, say). Knows nothing about cpal, so
//! its tests run without a sound card.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::anyhow;

/// When to stop reopening a device and count it as lost.
pub(crate) struct ReopenPolicy {
    /// How long to wait before each attempt after a failure; when the last
    /// attempt fails too, the device is lost.
    pub(crate) backoff: &'static [Duration],
    /// A device reopened this many times within `window` that fails again
    /// is lost, so one that opens and dies straight away doesn't loop
    /// forever.
    pub(crate) max_reopens: usize,
    pub(crate) window: Duration,
}

pub(crate) const REOPEN: ReopenPolicy = ReopenPolicy {
    backoff: &[
        Duration::from_millis(500),
        Duration::from_secs(1),
        Duration::from_secs(2),
    ],
    max_reopens: 3,
    window: Duration::from_secs(30),
};
const SIGNALS: usize = 4;

enum Signal {
    Stop,
    Fault,
}

/// Handed to each opened stream so its error callback can ask for a
/// reopen. Never blocks: a full queue already holds a wake-up.
#[derive(Clone)]
pub(crate) struct Faults(SyncSender<Signal>);

impl Faults {
    pub(crate) fn report(&self) {
        if let Err(TrySendError::Disconnected(_)) = self.0.try_send(Signal::Fault) {
            tracing::debug!("audio: fault after the device thread ended");
        }
    }
}

/// Owns the device thread; dropping it stops the stream.
pub(crate) struct DeviceThread {
    signals: SyncSender<Signal>,
    stop: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
}

impl DeviceThread {
    /// Opens the stream on a new thread and returns once the first open
    /// worked or failed. `open` runs again on that thread for each reopen.
    pub(crate) fn spawn<S: 'static>(
        what: &'static str,
        policy: &'static ReopenPolicy,
        mut open: impl FnMut(Faults) -> anyhow::Result<S> + Send + 'static,
    ) -> anyhow::Result<Self> {
        let (signals, received) = mpsc::sync_channel(SIGNALS);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(AtomicBool::new(false));
        let faults = Faults(signals.clone());
        let (thread_stop, thread_lost) = (stop.clone(), lost.clone());
        thread::Builder::new()
            .name(format!("snak-{what}"))
            .spawn(move || {
                let stream = match open(faults.clone()) {
                    Ok(stream) => stream,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                let mut reopen = || open(faults.clone());
                let watch = Watch {
                    what,
                    signals: &received,
                    stop: &thread_stop,
                    policy,
                };
                if watch.run(stream, &mut reopen) == Outcome::Lost {
                    thread_lost.store(true, Ordering::Relaxed);
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("{what} thread ended"))??;
        Ok(Self {
            signals,
            stop,
            lost,
        })
    }

    /// The device failed and could not be reopened, or kept failing.
    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

impl Drop for DeviceThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.signals.try_send(Signal::Stop);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Stopped,
    Lost,
}

enum Reopen<S> {
    Opened(S),
    Stopped,
    Failed,
}

struct Watch<'a> {
    what: &'static str,
    signals: &'a Receiver<Signal>,
    stop: &'a AtomicBool,
    policy: &'a ReopenPolicy,
}

impl Watch<'_> {
    fn run<S>(&self, mut stream: S, open: &mut impl FnMut() -> anyhow::Result<S>) -> Outcome {
        let mut reopened = VecDeque::with_capacity(self.policy.max_reopens);
        loop {
            if self.stopped() {
                return Outcome::Stopped;
            }
            match self.signals.recv() {
                Ok(Signal::Fault) if !self.stopped() => {}
                Ok(_) | Err(_) => return Outcome::Stopped,
            }
            drop(stream);
            let now = Instant::now();
            reopened.retain(|at: &Instant| now.duration_since(*at) < self.policy.window);
            if reopened.len() >= self.policy.max_reopens {
                tracing::warn!(
                    device = self.what,
                    reopens = reopened.len(),
                    "audio: device keeps failing; giving up"
                );
                return Outcome::Lost;
            }
            tracing::warn!(device = self.what, "audio: device failed; reopening");
            stream = match self.reopen(open) {
                Reopen::Opened(fresh) => {
                    reopened.push_back(Instant::now());
                    fresh
                }
                Reopen::Stopped => return Outcome::Stopped,
                Reopen::Failed => {
                    tracing::warn!(
                        device = self.what,
                        attempts = self.policy.backoff.len(),
                        "audio: device lost; giving up"
                    );
                    return Outcome::Lost;
                }
            };
        }
    }

    fn reopen<S>(&self, open: &mut impl FnMut() -> anyhow::Result<S>) -> Reopen<S> {
        for (attempt, delay) in self.policy.backoff.iter().enumerate() {
            if self.sleep(*delay) {
                return Reopen::Stopped;
            }
            match open() {
                Ok(stream) => {
                    tracing::info!(device = self.what, attempt = attempt + 1, "audio: reopened");
                    return Reopen::Opened(stream);
                }
                Err(error) => tracing::warn!(
                    device = self.what,
                    attempt = attempt + 1,
                    %error,
                    "audio: reopen failed"
                ),
            }
        }
        Reopen::Failed
    }

    /// Waits out `delay`, ignoring faults from the stream already dropped.
    /// True when asked to stop meanwhile.
    fn sleep(&self, delay: Duration) -> bool {
        let deadline = Instant::now() + delay;
        loop {
            if self.stopped() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match self.signals.recv_timeout(left) {
                Ok(Signal::Fault) => {}
                Err(RecvTimeoutError::Timeout) => return false,
                Ok(Signal::Stop) | Err(RecvTimeoutError::Disconnected) => return true,
            }
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use anyhow::bail;

    use super::*;

    const FAST: ReopenPolicy = ReopenPolicy {
        backoff: &[Duration::from_millis(5); 3],
        max_reopens: 3,
        window: Duration::from_secs(30),
    };

    struct Stream {
        alive: Arc<AtomicUsize>,
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            self.alive.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct Fake {
        opens: AtomicUsize,
        alive: Arc<AtomicUsize>,
        faults: Mutex<Option<Faults>>,
        fail_from: usize,
    }

    impl Fake {
        fn new(fail_from: usize) -> Arc<Self> {
            Arc::new(Self {
                opens: AtomicUsize::new(0),
                alive: Arc::new(AtomicUsize::new(0)),
                faults: Mutex::new(None),
                fail_from,
            })
        }

        fn spawn(self: &Arc<Self>) -> anyhow::Result<DeviceThread> {
            let fake = self.clone();
            DeviceThread::spawn("test", &FAST, move |faults| {
                let n = fake.opens.fetch_add(1, Ordering::SeqCst);
                if n >= fake.fail_from {
                    bail!("no device");
                }
                *fake.faults.lock().unwrap_or_else(|e| e.into_inner()) = Some(faults);
                fake.alive.fetch_add(1, Ordering::SeqCst);
                Ok(Stream {
                    alive: fake.alive.clone(),
                })
            })
        }

        fn fail(&self) {
            if let Some(faults) = self
                .faults
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                faults.report();
            }
        }

        fn opens(&self) -> usize {
            self.opens.load(Ordering::SeqCst)
        }

        fn alive(&self) -> usize {
            self.alive.load(Ordering::SeqCst)
        }
    }

    fn eventually(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_device_that_cannot_open_fails_the_open() {
        let fake = Fake::new(0);
        assert!(fake.spawn().is_err());
    }

    #[test]
    fn a_failed_stream_is_replaced_by_a_new_one() {
        let fake = Fake::new(usize::MAX);
        let device = fake.spawn().expect("opens");
        fake.fail();
        eventually("the reopen", || fake.opens() == 2);
        eventually("one live stream", || fake.alive() == 1);
        assert!(!device.is_lost());
        fake.fail();
        eventually("a second reopen", || fake.opens() == 3);
        assert!(!device.is_lost());
    }

    #[test]
    fn the_device_is_lost_after_every_reopen_fails() {
        let fake = Fake::new(1);
        let device = fake.spawn().expect("opens");
        fake.fail();
        eventually("lost", || device.is_lost());
        assert_eq!(fake.opens(), 1 + FAST.backoff.len());
        assert_eq!(fake.alive(), 0);
    }

    #[test]
    fn a_device_that_keeps_dying_right_after_reopening_is_lost() {
        let fake = Fake::new(usize::MAX);
        let device = fake.spawn().expect("opens");
        for reopen in 1..=FAST.max_reopens {
            fake.fail();
            eventually("the reopen", || fake.opens() == 1 + reopen);
            assert!(!device.is_lost());
        }
        fake.fail();
        eventually("lost", || device.is_lost());
        assert_eq!(fake.opens(), 1 + FAST.max_reopens);
        assert_eq!(fake.alive(), 0);
    }

    #[test]
    fn dropping_the_handle_stops_the_stream() {
        let fake = Fake::new(usize::MAX);
        let device = fake.spawn().expect("opens");
        assert_eq!(fake.alive(), 1);
        drop(device);
        eventually("the stream to stop", || fake.alive() == 0);
    }

    #[test]
    fn dropping_the_handle_while_reopening_stops_trying() {
        let fake = Fake::new(1);
        let device = fake.spawn().expect("opens");
        fake.fail();
        drop(device);
        thread::sleep(FAST.backoff[0] * 4 * FAST.backoff.len() as u32);
        assert!(fake.opens() <= 2, "{} opens", fake.opens());
    }
}
