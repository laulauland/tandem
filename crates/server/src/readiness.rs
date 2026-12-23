//! Whether this host should get traffic, decided from a snapshot.
//!
//! A background task probes the bucket and puts the result in a
//! [`HostStatus`]. [`readiness`] turns one snapshot into one answer without
//! I/O, so a request for `/readyz` costs nothing and cannot hang on the bucket.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How often the background task probes the bucket.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(15);

/// How long one successful probe keeps the host ready: about three probes.
///
/// This is the only rule. A single failed probe does not take a host out of
/// service, and a probe that never answers needs no special case.
pub const READY_FOR: Duration = Duration::from_secs(45);

/// What the host knows about itself at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostStatus {
    pub role: Role,
    /// When the last successful probe started. The bucket proved nothing about
    /// the time after that.
    pub last_success: Option<Instant>,
    /// The fixed word for the last failure since that success.
    pub last_failure: Option<&'static str>,
}

/// Which part this host has among the hosts of one bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// It serves reads and publishes.
    Active,
    /// It waits to take over from the active host.
    Standby,
    /// It has the lease, and opens its repositories.
    Opening,
    /// It lost the lease, and starts again. Another host can be the active one.
    Fenced,
}

impl std::fmt::Display for Role {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Active => "active",
            Self::Standby => "standby (waits to take over)",
            Self::Opening => "opening its repositories",
            Self::Fenced => "fenced (it lost the lease and starts again)",
        })
    }
}

impl HostStatus {
    /// A host that has not probed its bucket yet.
    pub const fn starting(role: Role) -> Self {
        Self {
            role,
            last_success: None,
            last_failure: None,
        }
    }

    pub fn with_success(self, started: Instant) -> Self {
        Self {
            last_success: Some(started),
            last_failure: None,
            ..self
        }
    }

    pub fn with_failure(self, reason: &'static str) -> Self {
        Self {
            last_failure: Some(reason),
            ..self
        }
    }
}

/// The body of `/readyz`.
///
/// Anyone can read it, so it has only fixed words: no repository names, no
/// bucket location, and no error text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Readiness {
    pub ready: bool,
    pub role: Role,
    /// Empty if and only if the host is ready.
    pub reasons: Vec<&'static str>,
}

pub fn readiness(status: &HostStatus, now: Instant) -> Readiness {
    let role = match status.role {
        Role::Active => None,
        Role::Standby => Some("role_standby"),
        Role::Opening => Some("role_opening"),
        Role::Fenced => Some("role_fenced"),
    };
    let usable = status
        .last_success
        .is_some_and(|started| now.saturating_duration_since(started) < READY_FOR);
    // Only the active host probes the bucket.
    let pending = role.is_none().then_some("bucket_probe_pending");
    let bucket = (!usable).then(|| status.last_failure.or(pending)).flatten();
    let reasons: Vec<_> = [role, bucket].into_iter().flatten().collect();
    Readiness {
        ready: reasons.is_empty(),
        role: status.role,
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_ready_only_if_it_is_active_and_succeeded_recently() {
        let start = Instant::now();
        let last_moment = start + READY_FOR - Duration::from_nanos(1);
        let expired = start + READY_FOR;
        for role in [Role::Active, Role::Standby, Role::Opening, Role::Fenced] {
            let starting = HostStatus::starting(role);
            let passed = starting.with_success(start);
            for (status, now, usable) in [
                (starting, start, false),
                (starting.with_failure("x"), start, false),
                (passed, start, true),
                (passed, last_moment, true),
                (passed, expired, false),
                // A failure neither ends nor extends what the success gave.
                (passed.with_failure("x"), last_moment, true),
                (passed.with_failure("x"), expired, false),
            ] {
                let answer = readiness(&status, now);
                assert_eq!(answer.ready, usable && role == Role::Active, "{status:?}");
                assert_eq!(answer.reasons.is_empty(), answer.ready, "{answer:?}");
                assert_eq!(answer.role, role);
            }
        }
    }

    #[test]
    fn the_answer_names_every_reason() {
        let now = Instant::now();
        let fenced = HostStatus::starting(Role::Fenced);
        assert_eq!(
            serde_json::to_value(readiness(&fenced.with_failure("bucket_write_failed"), now))
                .unwrap(),
            serde_json::json!({
                "ready": false,
                "role": "fenced",
                "reasons": ["role_fenced", "bucket_write_failed"],
            })
        );
        let standby = HostStatus::starting(Role::Standby);
        assert_eq!(readiness(&standby, now).reasons, ["role_standby"]);
        let opening = HostStatus::starting(Role::Opening);
        assert_eq!(readiness(&opening, now).reasons, ["role_opening"]);
        let active = HostStatus::starting(Role::Active);
        assert_eq!(readiness(&active, now).reasons, ["bucket_probe_pending"]);
        // A success makes an older failure history.
        let recovered = fenced.with_failure("bucket_write_failed").with_success(now);
        assert_eq!(readiness(&recovered, now).reasons, ["role_fenced"]);
        assert_eq!(recovered.last_failure, None);
    }
}
