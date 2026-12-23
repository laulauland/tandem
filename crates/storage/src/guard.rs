//! Until when this server may use the bucket.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Every call through a store checks its guard immediately before it is sent,
/// and stops at the deadline. A default guard has no deadline.
///
/// A check cannot recall a request that was sent, or that waited between the
/// check and the send. So each write must also be harmless when it arrives late.
#[derive(Clone, Default)]
pub struct Guard(Option<Arc<Shared>>);

#[derive(Default)]
struct Shared {
    /// Nanoseconds on the clock of [`now`]. One owner sets it.
    deadline: AtomicU64,
    pause: OnceLock<Pause>,
}

type Pause = Box<dyn Fn(&'static str, &str) + Send + Sync>;

/// The time of this machine since its start, also while it was suspended. Only
/// times of one machine can be compared.
pub fn now() -> Duration {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
    // On macOS this one counts while the machine sleeps.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for the write.
    let result = unsafe { libc::clock_gettime(CLOCK, &mut time) };
    assert_eq!(result, 0, "the system has no clock that counts suspend");
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

impl Guard {
    /// A guard that is closed until its owner sets a deadline.
    pub fn closed() -> Self {
        Self(Some(Arc::default()))
    }

    /// Let calls through until `deadline`; `None` closes the guard now.
    pub fn set(&self, deadline: Option<Duration>) {
        let shared = self.0.as_ref().expect("this guard has no deadline");
        let deadline = deadline.map_or(0, |deadline| deadline.as_nanos() as u64);
        shared.deadline.store(deadline, Ordering::SeqCst);
    }

    /// The time to the deadline, or `None` for a guard without one.
    pub fn time_left(&self) -> Option<Duration> {
        let shared = self.0.as_ref()?;
        let deadline = Duration::from_nanos(shared.deadline.load(Ordering::SeqCst));
        Some(deadline.saturating_sub(now()))
    }

    pub fn is_open(&self) -> bool {
        self.time_left() != Some(Duration::ZERO)
    }

    pub fn check(&self) -> Result<(), GuardClosed> {
        self.is_open().then_some(()).ok_or(GuardClosed)
    }

    /// A fault seam for tests: `pause` gets each operation and its key after the
    /// check and before the send. That is where a stopped process can wake up.
    pub fn pause_before_calls(&self, pause: impl Fn(&'static str, &str) + Send + Sync + 'static) {
        let shared = self.0.as_ref().expect("this guard has no deadline");
        let is_first = shared.pause.set(Box::new(pause)).is_ok();
        assert!(is_first, "this guard has its pause already");
    }

    pub(crate) fn before_call(
        &self,
        operation: &'static str,
        key: &str,
    ) -> Result<(), GuardClosed> {
        self.check()?;
        if let Some(pause) = self.0.as_ref().and_then(|shared| shared.pause.get()) {
            pause(operation, key);
        }
        Ok(())
    }

    /// Run one bucket request until the guard closes. The clock is read before
    /// each step, so a process that wakes up late sends no more.
    #[cfg(feature = "s3")]
    pub(crate) async fn run<T>(
        &self,
        request: impl std::future::Future<Output = T>,
    ) -> Result<T, GuardClosed> {
        let mut request = std::pin::pin!(request);
        loop {
            let step = std::future::poll_fn(|context| match self.check() {
                Err(closed) => std::task::Poll::Ready(Err(closed)),
                Ok(()) => request.as_mut().poll(context).map(Ok),
            });
            // The deadline can move while the request runs. A request without
            // progress is not polled, so look again from time to time.
            if let Ok(result) = tokio::time::timeout(Duration::from_millis(200), step).await {
                return result;
            }
        }
    }
}

impl fmt::Debug for Guard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Guard({:?})", self.time_left())
    }
}

/// The call was not sent, or was stopped: this server is not the active one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardClosed;

impl fmt::Display for GuardClosed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("this server does not hold the lease of its bucket")
    }
}

impl std::error::Error for GuardClosed {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_is_open_until_its_deadline() {
        assert!(Guard::default().is_open());
        assert_eq!(Guard::default().time_left(), None);
        let guard = Guard::closed();
        assert_eq!(guard.check(), Err(GuardClosed));
        guard.set(Some(now() + Duration::from_secs(60)));
        assert_eq!(guard.clone().check(), Ok(()));
        assert!(guard.time_left().unwrap() > Duration::from_secs(50));
        guard.set(Some(now()));
        assert_eq!(guard.check(), Err(GuardClosed));
        guard.set(Some(now() + Duration::from_secs(60)));
        guard.set(None);
        assert_eq!(guard.check(), Err(GuardClosed));
    }

    #[cfg(feature = "s3")]
    #[tokio::test]
    async fn a_request_stops_when_the_guard_closes_and_not_before() {
        let guard = Guard::closed();
        let mut polls = 0;
        let request = std::future::poll_fn(|_| {
            polls += 1;
            std::task::Poll::<()>::Pending
        });
        assert_eq!(guard.run(request).await, Err(GuardClosed));
        assert_eq!(polls, 0, "a closed guard sends nothing");

        // The deadline moves while the request runs, and the request goes on.
        guard.set(Some(now() + Duration::from_millis(300)));
        let request = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            guard.set(Some(now() + Duration::from_secs(60)));
            tokio::time::sleep(Duration::from_millis(400)).await;
            7
        };
        assert_eq!(guard.run(request).await, Ok(7));

        guard.set(Some(now() + Duration::from_millis(100)));
        let started = std::time::Instant::now();
        let hangs = std::future::pending::<()>();
        assert_eq!(guard.run(hangs).await, Err(GuardClosed));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
