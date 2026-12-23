//! Whether a read that failed is tried again, and after how long.
//!
//! Reads of immutable objects are safe to repeat, so a full server and a
//! restart of some seconds cost a checkout time and not its result.

use std::hash::{BuildHasher as _, RandomState};
use std::time::Duration;

use anyhow::{Context as _, Error, Result};
use reqwest::blocking::Response;
use reqwest::{header, StatusCode};

use crate::TandemClient;

/// The wait after the first failure; it doubles with each one that follows.
pub(crate) const FIRST_WAIT: Duration = Duration::from_millis(500);
const MAX_WAIT: Duration = Duration::from_secs(8);

/// Failures in a row that end the retries. A broken server gets about 15
/// seconds to come back. A busy one is alive, so it gets about a minute.
const MAX_BROKEN: u32 = 6;
const MAX_BUSY: u32 = 10;

/// Why a read did not give all that it was asked for.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The server is full and names a time to come back.
    Busy(Duration),
    /// The connection broke, or nothing behind it could answer.
    Broken(Error),
    /// Asking again cannot help.
    Final(Error),
}

impl Failure {
    /// A request without a complete answer. One that ran into the long request
    /// timeout is not repeated: the server is stuck, not away.
    pub(crate) fn of_transport(error: Error) -> Self {
        let stuck = error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|error| error.is_timeout() && !error.is_connect());
        match stuck {
            true => Self::Final(error),
            false => Self::Broken(error),
        }
    }

    /// Pass a good response on.
    pub(crate) fn check(response: Response, what: &str) -> Result<Response, Self> {
        let status = response.status();
        if let Some(wait) = come_back(&response) {
            return Err(Self::Busy(wait));
        }
        TandemClient::check(response, what).map_err(|error| match status {
            StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT => Self::Broken(error),
            _ => Self::Final(error),
        })
    }
}

fn come_back(response: &Response) -> Option<Duration> {
    if response.status() != StatusCode::SERVICE_UNAVAILABLE {
        return None;
    }
    let seconds = response.headers().get(header::RETRY_AFTER)?;
    Some(Duration::from_secs(seconds.to_str().ok()?.parse().ok()?))
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Wait(Duration),
    GiveUp,
}

/// The failures since the last progress. Make a new one after progress.
#[derive(Debug)]
pub(crate) struct Retry {
    first_wait: Duration,
    /// Spreads clients that failed together.
    random: u64,
    busy: u32,
    broken: u32,
}

impl Retry {
    pub(crate) fn new(first_wait: Duration) -> Self {
        Self {
            first_wait,
            random: RandomState::new().hash_one(0u8),
            busy: 0,
            broken: 0,
        }
    }

    fn after(&mut self, failure: &Failure) -> Next {
        let (count, limit, first_wait) = match failure {
            Failure::Busy(wait) => (&mut self.busy, MAX_BUSY, *wait),
            Failure::Broken(_) => (&mut self.broken, MAX_BROKEN, self.first_wait),
            Failure::Final(_) => return Next::GiveUp,
        };
        *count += 1;
        if *count == limit {
            return Next::GiveUp;
        }
        let wait = first_wait.saturating_mul(1 << (*count - 1)).min(MAX_WAIT);
        Next::Wait(wait + wait / 2 * (self.random % 101) as u32 / 100)
    }

    /// Sleep until it is time to try again, or return the error to give up
    /// with.
    pub(crate) fn wait(&mut self, failure: Failure) -> Result<()> {
        let next = self.after(&failure);
        let error = match failure {
            Failure::Final(error) => return Err(error),
            Failure::Busy(_) => anyhow::anyhow!("the server is busy"),
            Failure::Broken(error) => error,
        };
        match next {
            Next::Wait(wait) => {
                tracing::debug!(?wait, error = %format!("{error:#}"), "a read failed; trying again");
                std::thread::sleep(wait);
                Ok(())
            }
            Next::GiveUp => Err(error).with_context(|| {
                format!("no progress after {} failed reads", self.busy + self.broken)
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn retry(random: u64) -> Retry {
        Retry {
            random,
            ..Retry::new(FIRST_WAIT)
        }
    }

    fn broken() -> Failure {
        Failure::Broken(anyhow::anyhow!("reset"))
    }

    /// The waits in milliseconds until the retries end.
    fn waits(failure: impl Fn() -> Failure) -> Vec<u128> {
        let mut retry = retry(0);
        std::iter::from_fn(|| match retry.after(&failure()) {
            Next::Wait(wait) => Some(wait.as_millis()),
            Next::GiveUp => None,
        })
        .collect()
    }

    /// What one GET makes of a server that does `serve` with its connection.
    fn failure_of(serve: fn(std::net::TcpStream)) -> Failure {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || serve(listener.accept().unwrap().0));
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(SECOND)
            .build()
            .unwrap();
        let error = client.get(url).send().unwrap_err();
        server.join().unwrap();
        Failure::of_transport(error.into())
    }

    #[test]
    fn a_broken_connection_is_tried_again_and_a_stuck_server_is_not() {
        let broken = failure_of(drop);
        assert!(matches!(broken, Failure::Broken(_)), "{broken:?}");
        // Says nothing until the client hangs up.
        let stuck = failure_of(|mut stream| {
            std::io::copy(&mut stream, &mut std::io::sink()).ok();
        });
        assert!(matches!(stuck, Failure::Final(_)), "{stuck:?}");
    }

    #[test]
    fn waits_double_up_to_a_limit_and_end() {
        assert_eq!(waits(broken), [500, 1000, 2000, 4000, 8000]);
        assert_eq!(
            waits(|| Failure::Busy(SECOND)),
            [1000, 2000, 4000, 8000, 8000, 8000, 8000, 8000, 8000]
        );
        assert_eq!(
            waits(|| Failure::Busy(Duration::from_secs(u64::MAX))),
            [8000; 9]
        );
        assert!(waits(|| Failure::Final(anyhow::anyhow!("no"))).is_empty());
    }

    #[test]
    fn a_busy_server_does_not_use_up_the_chances_of_a_broken_one() {
        let mut retry = retry(0);
        for _ in 1..MAX_BUSY {
            assert_ne!(retry.after(&Failure::Busy(SECOND)), Next::GiveUp);
        }
        assert_eq!(retry.after(&broken()), Next::Wait(FIRST_WAIT));
        assert_eq!(retry.after(&Failure::Busy(SECOND)), Next::GiveUp);
    }

    #[test]
    fn random_adds_up_to_half_of_the_wait() {
        for (random, percent) in [(0, 100), (50, 125), (100, 150), (101, 100)] {
            let wait = retry(random).after(&Failure::Busy(SECOND));
            assert_eq!(wait, Next::Wait(SECOND * percent / 100), "{random}");
        }
    }
}
