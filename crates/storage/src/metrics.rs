//! What a running host reports about itself, in Prometheus terms.
//!
//! One `Metrics` belongs to one host and is passed down by handle. There is no
//! process-wide recorder, so two hosts in one test process never see each
//! other's numbers. It lives in this crate because this is the lowest layer
//! that has something to measure and that only the server side depends on.
//!
//! Every label value comes from a fixed set, except the repository name on the
//! publish series. That one is capped at [`MAX_REPOSITORY_LABELS`]. Commits,
//! paths, and users are never labels: their number has no limit, and the first
//! two are repository content.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use prometheus_client::encoding::prometheus_text;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::{Metric, Registry};

use crate::disk::DiskSpace;

/// The `Content-Type` of [`Metrics::render`].
pub const CONTENT_TYPE: &str = prometheus_text::CONTENT_TYPE;

/// How many repositories get publish series of their own.
///
/// The first ones keep them until the process ends, so that a counter does not
/// restart when the host evicts and reopens a repository. All later ones share
/// [`OTHER_REPOSITORIES`].
pub const MAX_REPOSITORY_LABELS: usize = 100;

/// The shared publish series. No repository can have this name, because
/// repository names cannot start with an underscore.
pub const OTHER_REPOSITORIES: &str = "_other";

type Labels<const N: usize> = [(&'static str, Cow<'static, str>); N];
/// Time that has parts of a second.
type Seconds = Gauge<f64, AtomicU64>;
type Counters<const N: usize> = Family<Labels<N>, Counter>;
type Gauges<const N: usize> = Family<Labels<N>, Gauge>;
type Histograms<const N: usize> = Family<Labels<N>, Histogram, fn() -> Histogram>;

/// From a local cache hit (well below 1 ms) to a cold bucket recovery (1 min).
fn seconds() -> Histogram {
    Histogram::new([
        0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
        60.0,
    ])
}

/// 1 KiB to the 64 MiB limit of one WAL entry.
fn bytes() -> Histogram {
    Histogram::new((0..9).map(|power| 1024.0 * 4f64.powi(power)))
}

/// Handles to the metrics of one host. A clone reports to the same host.
#[derive(Clone)]
pub struct Metrics(Arc<Inner>);

struct Inner {
    registry: Registry,
    /// The repositories that have publish series of their own.
    repositories: Mutex<BTreeSet<String>>,

    http_requests: Counters<3>,
    http_duration: Histograms<2>,
    event_subscribers: Gauge,
    body_wait: Histogram,

    object_streams: StreamMetrics,
    history_streams: StreamMetrics,

    publish_lane_closed: Gauges<1>,
    publish_queued: Gauges<1>,
    publish_rejected: Counters<2>,
    publish_wait: Histograms<1>,
    publish_phase: Histograms<1>,
    publish_group_age: Gauges<1>,
    /// When the group in progress of each publisher began, with its label.
    publish_groups: Mutex<BTreeMap<String, (String, Instant)>>,

    bucket_duration: Histograms<2>,
    bucket_failures: AtomicU64,
    bucket_bytes: Counters<2>,
    wal_entry_bytes: Histogram,

    land_duration: Histograms<1>,
    compaction_duration: Histograms<1>,
    compaction_packed: Counter,
    untrusted_caches: Counter,
    compaction_last: Gauge<f64, AtomicU64>,
    lock_wait: Histograms<1>,
    lock_hold: Histograms<1>,

    cache: CacheMetrics,

    actor_state: Gauges<2>,
    actor_queue_depth: Gauges<1>,
    actor_errors: Counters<1>,

    lease_epoch: Gauge,
    lease_renewal_failures: Counter,
    lease_takeover: Seconds,

    /// Locked from the first assignment to the end of the page, so that each
    /// page has the gauges of one sample.
    sampled: Mutex<SampledGauges>,
}

#[derive(Default)]
struct SampledGauges {
    ready: Gauge,
    lease_active: Gauge,
    lease_left: Seconds,
    resident_engines: Gauge,
    resident_engines_limit: Gauge,
    staged_bytes: Gauge,
    staged_bytes_limit: Gauge,
    cache_used_bytes: Gauge,
    damaged_caches: Gauge,
    disk_free_bytes: Gauge,
    disk_bytes: Gauge,
    repositories_behind: Gauges<1>,
    uncompacted_entries: Gauge,
    uncompacted_bytes: Gauge,
}

/// Values that another part of the host already owns, read at scrape time
/// instead of being counted a second time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostSample {
    pub ready: bool,
    /// The time to the deadline of the lease. `None`: this host needs none.
    pub lease_left: Option<Duration>,
    pub resident_engines: usize,
    pub resident_engines_limit: usize,
    pub staged_bytes: usize,
    pub staged_bytes_limit: usize,
    pub cache_used_bytes: u64,
    pub damaged_caches: usize,
    pub disk: DiskSpace,
    pub repositories_behind: RepositoriesBehind,
    /// Of the open repository that has the most.
    pub uncompacted_entries: usize,
    /// Also of the one that has the most, which can be another one.
    pub uncompacted_bytes: u64,
}

/// How many open repositories take no writes, by the cause. Each can still
/// answer reads, and the other repositories are not affected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepositoriesBehind {
    pub behind: usize,
    pub blocked: usize,
    pub poisoned: usize,
}

impl fmt::Debug for Metrics {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Metrics")
    }
}

impl Default for Metrics {
    fn default() -> Self {
        let mut registry = Registry::with_prefix("tandem");
        let r = &mut registry;
        let build: Gauges<1> = Family::default();
        build
            .get_or_create(&[("version", env!("CARGO_PKG_VERSION").into())])
            .set(1);
        register(r, "build_info", "Version of the running binary", build);

        let sampled = SampledGauges {
            ready: gauge(r, "ready", "1 if /readyz answers 200"),
            lease_active: gauge(
                r,
                "lease_active",
                "1 if this server is the active one of its bucket",
            ),
            lease_left: register(
                r,
                "lease_seconds_left",
                "Time until this server stops without a renewal of its lease",
                Seconds::default(),
            ),
            resident_engines: gauge(r, "resident_engines", "Repositories open in memory"),
            resident_engines_limit: gauge(
                r,
                "resident_engines_limit",
                "Most repositories open in memory at one time",
            ),
            staged_bytes: gauge(
                r,
                "staged_bytes",
                "Object bytes that running publishes hold in memory",
            ),
            staged_bytes_limit: gauge(
                r,
                "staged_bytes_limit",
                "Staged bytes at which publishes are refused",
            ),
            cache_used_bytes: gauge(
                r,
                "cache_used_bytes",
                "Bytes of the object caches and segment caches of the open repositories",
            ),
            damaged_caches: gauge(
                r,
                "damaged_caches",
                "Repository caches moved aside that wait for an operator",
            ),
            disk_free_bytes: gauge(
                r,
                "disk_free_bytes",
                "Free space of the file system with the data directory",
            ),
            disk_bytes: gauge(
                r,
                "disk_bytes",
                "Size of the file system with the data directory",
            ),
            repositories_behind: register(
                r,
                "repositories_behind",
                "Open repositories that have not applied the last index of the bucket",
                Family::default(),
            ),
            uncompacted_entries: gauge(
                r,
                "uncompacted_entries",
                "Published WAL entries after the last checkpoint, in the open repository with most",
            ),
            uncompacted_bytes: gauge(
                r,
                "uncompacted_bytes",
                "Uncompressed bytes of such entries, in the open repository with most",
            ),
        };

        let inner = Inner {
            repositories: Mutex::default(),
            http_requests: register(
                r,
                "http_requests",
                "Answered requests by route template",
                Family::default(),
            ),
            http_duration: timings(
                r,
                "http_request_duration_seconds",
                "Time to the response headers",
            ),
            event_subscribers: gauge(r, "event_subscribers", "Open event streams"),
            body_wait: register(
                r,
                "body_admission_wait_seconds",
                "Wait for the memory of a request body",
                seconds(),
            ),
            object_streams: StreamMetrics {
                active: gauge(
                    r,
                    "object_streams_active",
                    "Object streams that hold a place on this host",
                ),
                limit: gauge(
                    r,
                    "object_streams_limit",
                    "Object streams that can hold a place on this host",
                ),
                rejected: register(
                    r,
                    "object_streams_rejected",
                    "Object streams refused with 503 because every place was taken",
                    Counter::default(),
                ),
                hold: register(
                    r,
                    "object_stream_hold_seconds",
                    "Time a stream held its place, until its reader had it all",
                    seconds(),
                ),
                bytes: register(
                    r,
                    "object_stream_bytes",
                    "Object bytes read for streams",
                    Counter::default(),
                ),
            },
            history_streams: StreamMetrics {
                active: gauge(
                    r,
                    "history_streams_active",
                    "Operation history streams that hold a place on this host",
                ),
                limit: gauge(
                    r,
                    "history_streams_limit",
                    "Operation history streams that can hold a place on this host",
                ),
                rejected: register(
                    r,
                    "history_streams_rejected",
                    "Operation history streams refused with 503 because every place was taken",
                    Counter::default(),
                ),
                hold: register(
                    r,
                    "history_stream_hold_seconds",
                    "Time a stream held its place, until its reader had it all",
                    seconds(),
                ),
                bytes: register(
                    r,
                    "history_stream_bytes",
                    "Bytes of the records put into streams: operations, views, commits and their framing, without operations read only to find the way",
                    Counter::default(),
                ),
            },
            publish_lane_closed: register(
                r,
                "publish_lane_closed",
                "Repositories that take no publishes after a panic, until a restart",
                Family::default(),
            ),
            publish_queued: register(
                r,
                "publish_queued",
                "Publishes that wait for the next group",
                Family::default(),
            ),
            publish_rejected: register(
                r,
                "publish_rejected",
                "Publishes refused before they were tried",
                Family::default(),
            ),
            publish_wait: timings(r, "publish_wait_seconds", "Wait for a publish group"),
            publish_phase: timings(r, "publish_phase_seconds", "Steps of a publish group"),
            publish_group_age: register(
                r,
                "publish_group_age_seconds",
                "Time since the publish group in progress began, or 0",
                Family::default(),
            ),
            publish_groups: Mutex::default(),
            bucket_duration: timings(
                r,
                "bucket_operation_duration_seconds",
                "Bucket calls by outcome; conflict is a lost compare-and-swap",
            ),
            bucket_failures: AtomicU64::new(0),
            bucket_bytes: register(
                r,
                "bucket_bytes",
                "Payload bytes to and from the bucket",
                Family::default(),
            ),
            wal_entry_bytes: register(
                r,
                "wal_entry_bytes",
                "Encoded size of the stored write-ahead entries",
                bytes(),
            ),
            land_duration: timings(r, "land_duration_seconds", "Landings by outcome"),
            compaction_duration: timings(
                r,
                "compaction_duration_seconds",
                "Compactions by outcome",
            ),
            compaction_last: register(
                r,
                "compaction_last_duration_seconds",
                "Time of the last compaction of this host that succeeded",
                Gauge::default(),
            ),
            compaction_packed: register(
                r,
                "compaction_packed_objects",
                "Objects that compaction moved into segments",
                Counter::default(),
            ),
            untrusted_caches: register(
                r,
                "untrusted_caches",
                "Local caches not used because the system can have lost writes to them",
                Counter::default(),
            ),
            lock_wait: timings(
                r,
                "repository_lock_wait_seconds",
                "Wait for the repository lock by operation",
            ),
            lock_hold: timings(
                r,
                "repository_lock_hold_seconds",
                "Time an operation held the repository lock",
            ),
            cache: CacheMetrics {
                hits: register(
                    r,
                    "cache_hits",
                    "Reads of cached objects and segments that needed no download",
                    Counter::default(),
                ),
                misses: register(
                    r,
                    "cache_misses",
                    "Segments downloaded from the bucket",
                    Counter::default(),
                ),
                evictions: register(
                    r,
                    "cache_evictions",
                    "Objects and segments evicted from the caches",
                    Counter::default(),
                ),
                lost_objects: register(
                    r,
                    "lost_objects",
                    "Times that an object of the bucket was found missing or damaged",
                    Counter::default(),
                ),
            },
            actor_state: register(
                r,
                "actor_state",
                "1 for the state that a background actor is in",
                Family::default(),
            ),
            actor_queue_depth: register(
                r,
                "actor_queue_depth",
                "Work items that wait for a background actor",
                Family::default(),
            ),
            actor_errors: register(
                r,
                "actor_errors",
                "Work items that failed in a background actor",
                Family::default(),
            ),
            lease_epoch: gauge(
                r,
                "lease_epoch",
                "How often a server took the lease of this bucket, as this server knows",
            ),
            lease_renewal_failures: register(
                r,
                "lease_renewal_failures",
                "Calls to renew the lease that failed",
                Counter::default(),
            ),
            lease_takeover: register(
                r,
                "lease_takeover_seconds",
                "From the last sign of the server before this one until this one served",
                Seconds::default(),
            ),
            sampled: Mutex::new(sampled),
            registry,
        };
        Self(Arc::new(inner))
    }
}

/// Register a metric and keep a handle to it.
fn register<M: Metric + Clone>(registry: &mut Registry, name: &str, help: &str, metric: M) -> M {
    registry.register(name, help, metric.clone());
    metric
}

fn gauge(registry: &mut Registry, name: &str, help: &str) -> Gauge {
    register(registry, name, help, Gauge::default())
}

fn timings<const N: usize>(registry: &mut Registry, name: &str, help: &str) -> Histograms<N> {
    register(
        registry,
        name,
        help,
        Family::new_with_constructor(seconds as fn() -> Histogram),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Metrics {
    /// The Prometheus text for this host. The caller supplies the sample, so
    /// that the gauges and the rest of the page describe the same moment.
    pub fn render(&self, sample: HostSample) -> String {
        let gauges = lock(&self.0.sampled);
        gauges.ready.set(i64::from(sample.ready));
        let left = sample
            .lease_left
            .map_or(f64::INFINITY, |left| left.as_secs_f64());
        gauges.lease_active.set(i64::from(left > 0.0));
        gauges.lease_left.set(left);
        gauges.resident_engines.set(sample.resident_engines as i64);
        gauges
            .resident_engines_limit
            .set(sample.resident_engines_limit as i64);
        gauges.staged_bytes.set(sample.staged_bytes as i64);
        gauges
            .staged_bytes_limit
            .set(sample.staged_bytes_limit as i64);
        gauges.cache_used_bytes.set(sample.cache_used_bytes as i64);
        gauges.damaged_caches.set(sample.damaged_caches as i64);
        gauges.disk_free_bytes.set(sample.disk.free as i64);
        gauges.disk_bytes.set(sample.disk.total as i64);
        gauges
            .uncompacted_entries
            .set(sample.uncompacted_entries as i64);
        gauges
            .uncompacted_bytes
            .set(sample.uncompacted_bytes as i64);
        let RepositoriesBehind {
            behind,
            blocked,
            poisoned,
        } = sample.repositories_behind;
        for (state, count) in [
            ("behind", behind),
            ("blocked", blocked),
            ("poisoned", poisoned),
        ] {
            gauges
                .repositories_behind
                .get_or_create(&[("state", state.into())])
                .set(count as i64);
        }
        self.sample_group_ages();

        let mut page = String::new();
        prometheus_text::encode(&mut page, &self.0.registry)
            .expect("writing to a String cannot fail");
        page
    }

    pub fn lease_taken(&self, epoch: u64) {
        self.0.lease_epoch.set(epoch as i64);
    }

    pub fn lease_renewal_failed(&self) {
        self.0.lease_renewal_failures.inc();
    }

    pub fn lease_took(&self, time: Duration) {
        self.0.lease_takeover.set(time.as_secs_f64());
    }

    /// The oldest group counts, where several repositories share a label.
    fn sample_group_ages(&self) {
        let named = lock(&self.0.repositories).clone();
        let mut ages: BTreeMap<String, i64> = named.into_iter().map(|name| (name, 0)).collect();
        if ages.len() == MAX_REPOSITORY_LABELS {
            ages.insert(OTHER_REPOSITORIES.to_string(), 0);
        }
        for (label, began) in lock(&self.0.publish_groups).values() {
            let age = ages.entry(label.clone()).or_default();
            *age = (*age).max(began.elapsed().as_secs() as i64);
        }
        for (label, age) in ages {
            let labels: Labels<1> = [("repository", label.into())];
            self.0.publish_group_age.get_or_create(&labels).set(age);
        }
    }

    /// `route` must be a route template, never the path of a request.
    pub fn http_request(&self, route: &str, method: &'static str, status: u16, elapsed: Duration) {
        let route: Cow<'static, str> = route.to_string().into();
        self.0
            .http_duration
            .get_or_create(&[("route", route.clone()), ("method", method.into())])
            .observe(elapsed.as_secs_f64());
        self.0
            .http_requests
            .get_or_create(&[
                ("route", route),
                ("method", method.into()),
                ("status", status.to_string().into()),
            ])
            .inc();
    }

    /// Count one open event stream until the guard drops.
    pub fn event_subscriber(&self) -> GaugeGuard {
        GaugeGuard::enter(&self.0.event_subscribers)
    }

    /// A request had to wait this long before the host read its body.
    pub fn body_waited(&self, elapsed: Duration) {
        self.0.body_wait.observe(elapsed.as_secs_f64());
    }

    /// Series of the whole host, because its repositories share the places.
    pub fn object_streams(&self) -> &StreamMetrics {
        &self.0.object_streams
    }

    /// The same for the streams of operations.
    pub fn history_streams(&self) -> &StreamMetrics {
        &self.0.history_streams
    }

    pub(crate) fn bucket_operation(
        &self,
        operation: &'static str,
        outcome: &'static str,
        elapsed: Duration,
    ) {
        self.0
            .bucket_duration
            .get_or_create(&[("operation", operation.into()), ("outcome", outcome.into())])
            .observe(elapsed.as_secs_f64());
        if outcome == "error" {
            self.0.bucket_failures.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn cache_not_trusted(&self) {
        self.0.untrusted_caches.inc();
    }

    /// Something that the bucket has to have is missing or damaged. The caller
    /// logs what it is. The same loss counts again each time that it is found.
    pub fn object_lost(&self) {
        self.0.cache.lost_objects.inc();
    }

    /// How many bucket calls of this host have failed. jj turns the error of a
    /// call into text, so a caller that must know if the bucket was the cause
    /// compares this number from before and after its work.
    pub fn bucket_failures(&self) -> u64 {
        self.0.bucket_failures.load(Ordering::SeqCst)
    }

    pub(crate) fn bucket_bytes(&self, key_class: &'static str, direction: &'static str, n: usize) {
        if n > 0 {
            self.0
                .bucket_bytes
                .get_or_create(&[
                    ("key_class", key_class.into()),
                    ("direction", direction.into()),
                ])
                .inc_by(n as u64);
        }
    }

    pub(crate) fn wal_entry_stored(&self, encoded_bytes: usize) {
        self.0.wal_entry_bytes.observe(encoded_bytes as f64);
    }

    pub fn landed(&self, outcome: &'static str, elapsed: Duration) {
        self.0
            .land_duration
            .get_or_create(&[("outcome", outcome.into())])
            .observe(elapsed.as_secs_f64());
    }

    /// `packed_objects` is `None` when the compaction failed.
    pub fn compacted(&self, packed_objects: Option<usize>, elapsed: Duration) {
        if packed_objects.is_some() {
            self.0.compaction_last.set(elapsed.as_secs_f64());
        }
        let outcome = if packed_objects.is_some() {
            "ok"
        } else {
            "error"
        };
        self.0
            .compaction_duration
            .get_or_create(&[("outcome", outcome.into())])
            .observe(elapsed.as_secs_f64());
        self.0
            .compaction_packed
            .inc_by(packed_objects.unwrap_or(0) as u64);
    }

    pub fn repository_lock_waited(&self, operation: &'static str, elapsed: Duration) {
        self.0
            .lock_wait
            .get_or_create(&[("operation", operation.into())])
            .observe(elapsed.as_secs_f64());
    }

    pub fn repository_lock_held(&self, operation: &'static str, elapsed: Duration) {
        self.0
            .lock_hold
            .get_or_create(&[("operation", operation.into())])
            .observe(elapsed.as_secs_f64());
    }

    pub fn cache(&self) -> CacheMetrics {
        self.0.cache.clone()
    }

    /// Publish series for one repository. See [`MAX_REPOSITORY_LABELS`].
    pub fn publisher(&self, repository: &str) -> PublishMetrics {
        let mut named = lock(&self.0.repositories);
        if named.len() < MAX_REPOSITORY_LABELS {
            named.insert(repository.to_string());
        }
        let label = if named.contains(repository) {
            repository
        } else {
            OTHER_REPOSITORIES
        };

        let labels: Labels<1> = [("repository", label.to_string().into())];
        let inner = &self.0;
        PublishMetrics {
            host: inner.clone(),
            name: repository.to_string(),
            repository: label.to_string(),
            closed: Share::of(inner.publish_lane_closed.get_or_create_owned(&labels)),
            queued: Share::of(inner.publish_queued.get_or_create_owned(&labels)),
            wait: inner.publish_wait.get_or_create_owned(&labels),
        }
    }

    /// The seam for a background actor: one handle, and one line per report.
    ///
    /// `states` is the complete set of states. All of them are reported from
    /// the start, so an alert on a state works before the actor enters it.
    pub fn actor(&self, name: &'static str, states: &'static [&'static str]) -> ActorMetrics {
        let labels: Labels<1> = [("actor", name.into())];
        ActorMetrics {
            states: states
                .iter()
                .map(|state| {
                    let labels = [("actor", name.into()), ("state", (*state).into())];
                    (*state, self.0.actor_state.get_or_create_owned(&labels))
                })
                .collect(),
            queue_depth: self.0.actor_queue_depth.get_or_create_owned(&labels),
            errors: self.0.actor_errors.get_or_create_owned(&labels),
        }
    }
}

/// Adds one to a gauge for as long as it lives.
#[derive(Debug)]
pub struct GaugeGuard(Gauge);

impl GaugeGuard {
    fn enter(gauge: &Gauge) -> Self {
        gauge.inc();
        Self(gauge.clone())
    }
}

impl Drop for GaugeGuard {
    fn drop(&mut self) {
        self.0.dec();
    }
}

/// Reports of the batch reads of one kind.
#[derive(Debug, Clone)]
pub struct StreamMetrics {
    active: Gauge,
    limit: Gauge,
    rejected: Counter,
    hold: Histogram,
    bytes: Counter,
}

impl StreamMetrics {
    pub fn limit(&self, places: usize) {
        self.limit.set(places as i64);
    }

    pub fn rejected(&self) {
        self.rejected.inc();
    }

    /// Count one stream until the guard drops, and then the time it took.
    pub fn admitted(&self) -> StreamGuard {
        StreamGuard {
            _active: GaugeGuard::enter(&self.active),
            hold: self.hold.clone(),
            started: Instant::now(),
        }
    }

    pub fn read(&self, bytes: usize) {
        self.bytes.inc_by(bytes as u64);
    }
}

/// See [`StreamMetrics::admitted`].
#[derive(Debug)]
pub struct StreamGuard {
    _active: GaugeGuard,
    hold: Histogram,
    started: Instant,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.hold.observe(self.started.elapsed().as_secs_f64());
    }
}

/// Counters of the object and segment caches, shared by every cache of one host.
///
/// They are counters of the host and not sums over the open caches: a sum gets
/// smaller when a repository closes, and Prometheus reads that as a restart.
#[derive(Debug, Clone, Default)]
pub struct CacheMetrics {
    pub(crate) hits: Counter,
    pub(crate) misses: Counter,
    pub(crate) evictions: Counter,
    /// See [`Metrics::object_lost`].
    pub(crate) lost_objects: Counter,
}

/// What one reporter adds to a gauge that several can share. It goes away with
/// the reporter.
struct Share {
    gauge: Gauge,
    value: i64,
}

impl Share {
    fn of(gauge: Gauge) -> Self {
        Self { gauge, value: 0 }
    }

    fn set(&mut self, value: i64) {
        self.gauge.inc_by(value - self.value);
        self.value = value;
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.set(0);
    }
}

/// Publish lane series of one repository. See [`Metrics::publisher`].
pub struct PublishMetrics {
    host: Arc<Inner>,
    name: String,
    /// The label.
    repository: String,
    closed: Share,
    queued: Share,
    wait: Histogram,
}

impl PublishMetrics {
    /// Count publishes that were refused.
    pub fn rejected(&self, reason: &'static str, publishes: usize) {
        self.host
            .publish_rejected
            .get_or_create(&[
                ("repository", self.repository.clone().into()),
                ("reason", reason.into()),
            ])
            .inc_by(publishes as u64);
    }

    /// The name for the log, also when the label is [`OTHER_REPOSITORIES`].
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn lane(&mut self, waiting: usize, is_closed: bool) {
        self.queued.set(waiting as i64);
        self.closed.set(is_closed.into());
    }

    /// When the group in progress began, or `None` between groups.
    pub fn group(&self, began: Option<Instant>) {
        let mut groups = lock(&self.host.publish_groups);
        match began {
            Some(began) => groups.insert(self.name.clone(), (self.repository.clone(), began)),
            None => groups.remove(&self.name),
        };
    }

    pub fn waited(&self, elapsed: Duration) {
        self.wait.observe(elapsed.as_secs_f64());
    }

    pub fn phase(&self, phase: &'static str, elapsed: Duration) {
        self.host
            .publish_phase
            .get_or_create(&[("phase", phase.into())])
            .observe(elapsed.as_secs_f64());
    }
}

/// Reports of one background actor. See [`Metrics::actor`].
#[derive(Debug, Clone)]
pub struct ActorMetrics {
    states: Vec<(&'static str, Gauge)>,
    queue_depth: Gauge,
    errors: Counter,
}

impl ActorMetrics {
    pub fn set_state(&self, state: &'static str) {
        debug_assert!(
            self.states.iter().any(|(name, _)| *name == state),
            "{state} is not a declared state"
        );
        for (name, gauge) in &self.states {
            gauge.set(i64::from(*name == state));
        }
    }

    /// The queue of one pass over the work. It is empty again when the guard
    /// drops, also when the pass is aborted.
    pub fn queue(&self) -> QueueGuard {
        QueueGuard(self.queue_depth.clone())
    }

    pub fn failed(&self) {
        self.errors.inc();
    }
}

/// See [`ActorMetrics::queue`].
#[derive(Debug)]
pub struct QueueGuard(Gauge);

impl QueueGuard {
    /// `items` does not include the one in progress.
    pub fn waiting(&self, items: usize) {
        self.0.set(items as i64);
    }
}

impl Drop for QueueGuard {
    fn drop(&mut self) {
        self.0.set(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const MS: Duration = Duration::from_millis(1);

    fn page(metrics: &Metrics) -> String {
        metrics.render(HostSample::default())
    }

    #[track_caller]
    fn assert_line(page: &str, line: &str) {
        assert!(
            page.lines().any(|actual| actual == line),
            "missing `{line}` in:\n{page}"
        );
    }

    #[test]
    fn hosts_in_one_process_do_not_share_metrics() {
        let (one, two) = (Metrics::default(), Metrics::default());
        one.landed("ok", MS);
        one.object_lost();
        assert_line(&page(&one), "tandem_lost_objects_total 1");
        assert_line(&page(&two), "tandem_lost_objects_total 0");
        assert_line(
            &page(&one),
            "tandem_land_duration_seconds_count{outcome=\"ok\"} 1",
        );
        assert!(!page(&two).contains("tandem_land_duration_seconds_count"));
    }

    #[test]
    fn a_sample_is_reported_as_it_was_given() {
        let page = Metrics::default().render(HostSample {
            ready: true,
            lease_left: Some(Duration::from_millis(2500)),
            resident_engines: 2,
            resident_engines_limit: 64,
            staged_bytes: 3,
            staged_bytes_limit: 4,
            cache_used_bytes: 5,
            damaged_caches: 9,
            disk: DiskSpace {
                free: 12,
                total: 13,
            },
            repositories_behind: RepositoriesBehind {
                behind: 6,
                blocked: 7,
                poisoned: 8,
            },
            uncompacted_entries: 10,
            uncompacted_bytes: 11,
        });
        for line in [
            "tandem_ready 1",
            "tandem_lease_seconds_left 2.5",
            "tandem_resident_engines 2",
            "tandem_resident_engines_limit 64",
            "tandem_staged_bytes 3",
            "tandem_staged_bytes_limit 4",
            "tandem_cache_used_bytes 5",
            "tandem_damaged_caches 9",
            "tandem_disk_free_bytes 12",
            "tandem_disk_bytes 13",
            "tandem_uncompacted_entries 10",
            "tandem_uncompacted_bytes 11",
            "tandem_repositories_behind{state=\"behind\"} 6",
            "tandem_repositories_behind{state=\"blocked\"} 7",
            "tandem_repositories_behind{state=\"poisoned\"} 8",
            concat!(
                "tandem_build_info{version=\"",
                env!("CARGO_PKG_VERSION"),
                "\"} 1"
            ),
        ] {
            assert_line(&page, line);
        }
    }

    #[test]
    fn requests_are_counted_by_route_method_and_status() {
        let metrics = Metrics::default();
        metrics.http_request("/api/ops/{id}", "GET", 200, MS);
        metrics.http_request("/api/ops/{id}", "GET", 404, MS);
        let page = page(&metrics);
        for line in [
            "tandem_http_requests_total{route=\"/api/ops/{id}\",method=\"GET\",status=\"200\"} 1",
            "tandem_http_requests_total{route=\"/api/ops/{id}\",method=\"GET\",status=\"404\"} 1",
            "tandem_http_request_duration_seconds_count{route=\"/api/ops/{id}\",method=\"GET\"} 2",
        ] {
            assert_line(&page, line);
        }
    }

    #[test]
    fn compaction_reports_outcome_and_packed_objects() {
        let metrics = Metrics::default();
        metrics.compacted(Some(7), 2 * MS);
        metrics.compacted(None, MS);
        let page = page(&metrics);
        assert_line(
            &page,
            "tandem_compaction_duration_seconds_count{outcome=\"ok\"} 1",
        );
        assert_line(
            &page,
            "tandem_compaction_duration_seconds_count{outcome=\"error\"} 1",
        );
        assert_line(&page, "tandem_compaction_packed_objects_total 7");
        assert_line(&page, "tandem_compaction_last_duration_seconds 0.002");
    }

    #[test]
    fn repository_work_is_reported() {
        let metrics = Metrics::default();
        metrics.repository_lock_waited("land", MS);
        metrics.repository_lock_held("land", 2 * MS);
        metrics.wal_entry_stored(4096);
        metrics.cache().hits.inc();
        let page = page(&metrics);
        for line in [
            "tandem_repository_lock_wait_seconds_sum{operation=\"land\"} 0.001",
            "tandem_repository_lock_hold_seconds_sum{operation=\"land\"} 0.002",
            "tandem_cache_hits_total 1",
            // The bounds go from 1 KiB to 64 MiB in steps of 4.
            "tandem_wal_entry_bytes_bucket{le=\"1024\"} 0",
            "tandem_wal_entry_bytes_bucket{le=\"4096\"} 1",
            "tandem_wal_entry_bytes_bucket{le=\"6.7108864e+07\"} 1",
        ] {
            assert_line(&page, line);
        }
    }

    #[test]
    fn an_event_subscriber_counts_while_its_guard_lives() {
        let metrics = Metrics::default();
        let guard = metrics.event_subscriber();
        assert_line(&page(&metrics), "tandem_event_subscribers 1");
        drop(guard);
        assert_line(&page(&metrics), "tandem_event_subscribers 0");
    }

    #[test]
    fn a_stream_counts_while_it_holds_its_place() {
        type Streams = fn(&Metrics) -> &StreamMetrics;
        let kinds: [(&str, Streams); 2] = [
            ("object", Metrics::object_streams),
            ("history", Metrics::history_streams),
        ];
        for (kind, streams) in kinds {
            let metrics = Metrics::default();
            let streams = streams(&metrics);
            streams.limit(3);
            let guard = streams.admitted();
            streams.rejected();
            streams.read(7);
            let during = page(&metrics);
            for line in [
                "streams_active 1",
                "streams_limit 3",
                "streams_rejected_total 1",
                "stream_hold_seconds_count 0",
                "stream_bytes_total 7",
            ] {
                assert_line(&during, &format!("tandem_{kind}_{line}"));
            }
            drop(guard);
            let after = page(&metrics);
            assert_line(&after, &format!("tandem_{kind}_streams_active 0"));
            assert_line(
                &after,
                &format!("tandem_{kind}_stream_hold_seconds_count 1"),
            );
        }
    }

    #[test]
    fn an_actor_is_in_exactly_one_of_its_states() {
        let metrics = Metrics::default();
        let actor = metrics.actor("lease", &["standby", "active"]);
        assert_line(
            &page(&metrics),
            "tandem_actor_state{actor=\"lease\",state=\"active\"} 0",
        );

        actor.set_state("standby");
        actor.set_state("active");
        let queue = actor.queue();
        queue.waiting(3);
        actor.failed();
        let during = page(&metrics);
        for line in [
            "tandem_actor_state{actor=\"lease\",state=\"standby\"} 0",
            "tandem_actor_state{actor=\"lease\",state=\"active\"} 1",
            "tandem_actor_queue_depth{actor=\"lease\"} 3",
            "tandem_actor_errors_total{actor=\"lease\"} 1",
        ] {
            assert_line(&during, line);
        }
        drop(queue);
        assert_line(
            &page(&metrics),
            "tandem_actor_queue_depth{actor=\"lease\"} 0",
        );
    }

    #[test]
    fn publish_series_follow_the_publish_and_outlive_the_repository() {
        let metrics = Metrics::default();
        let mut publisher = metrics.publisher("app");
        assert_line(
            &page(&metrics),
            "tandem_publish_lane_closed{repository=\"app\"} 0",
        );

        publisher.lane(3, true);
        publisher.waited(MS);
        publisher.phase("write", MS);
        publisher.rejected("queue_full", 2);
        let during = page(&metrics);
        for line in [
            "tandem_publish_lane_closed{repository=\"app\"} 1",
            "tandem_publish_queued{repository=\"app\"} 3",
            "tandem_publish_wait_seconds_count{repository=\"app\"} 1",
            "tandem_publish_phase_seconds_count{phase=\"write\"} 1",
            "tandem_publish_rejected_total{repository=\"app\",reason=\"queue_full\"} 2",
        ] {
            assert_line(&during, line);
        }

        // The host evicts the repository and opens it again.
        drop(publisher);
        metrics.publisher("app").rejected("queue_full", 1);
        let after = page(&metrics);
        for line in [
            "tandem_publish_rejected_total{repository=\"app\",reason=\"queue_full\"} 3",
            "tandem_publish_queued{repository=\"app\"} 0",
            "tandem_publish_lane_closed{repository=\"app\"} 0",
        ] {
            assert_line(&after, line);
        }
    }

    /// The repository labels of the page, which every series must agree on.
    fn repository_labels(page: &str) -> BTreeSet<String> {
        let labels = |series: &str| -> BTreeSet<String> {
            let prefix = format!("tandem_publish_{series}{{repository=\"");
            page.lines()
                .filter_map(|line| line.strip_prefix(&prefix)?.split('"').next())
                .map(str::to_string)
                .collect()
        };
        let open = labels("lane_closed");
        for series in ["queued", "wait_seconds_count"] {
            assert_eq!(labels(series), open, "{series}");
        }
        // The shared label comes with the last free name.
        assert!(labels("group_age_seconds").is_superset(&open));
        open
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        /// Whatever opens and closes, the first names keep their label and all
        /// later ones share one.
        #[test]
        fn the_first_repositories_keep_their_label(
            opens in prop::collection::vec((any::<u8>(), any::<bool>()), 0..400),
        ) {
            let metrics = Metrics::default();
            let mut open = Vec::new();
            let mut expected = BTreeSet::new();
            for (name, stays_open) in opens {
                let name = format!("r{name}");
                let publisher = metrics.publisher(&name);
                if stays_open {
                    open.push(publisher);
                }
                if expected.len() < MAX_REPOSITORY_LABELS || expected.contains(&name) {
                    expected.insert(name);
                } else {
                    expected.insert(OTHER_REPOSITORIES.to_string());
                }
            }
            prop_assert_eq!(repository_labels(&page(&metrics)), expected);
        }
    }

    #[test]
    fn repositories_past_the_limit_share_one_label() {
        let metrics = Metrics::default();
        // Create and delete, one after the other: never two at one time.
        for index in 0..MAX_REPOSITORY_LABELS + 10 {
            metrics
                .publisher(&format!("r{index}"))
                .rejected("queue_full", 1);
        }
        // A known name keeps its own series at the limit.
        metrics.publisher("r0").rejected("queue_full", 1);
        let page = page(&metrics);
        assert_eq!(repository_labels(&page).len(), MAX_REPOSITORY_LABELS + 1);
        for (label, count) in [("r0", 2), ("r99", 1), (OTHER_REPOSITORIES, 10)] {
            assert_line(
                &page,
                &format!(
                    "tandem_publish_rejected_total{{repository=\"{label}\",reason=\"queue_full\"}} {count}"
                ),
            );
        }
    }

    #[test]
    fn repositories_with_one_label_add_up() {
        let metrics = Metrics::default();
        for index in 0..MAX_REPOSITORY_LABELS {
            metrics.publisher(&format!("r{index}"));
        }
        let [mut one, mut other] = ["x", "y"].map(|name| metrics.publisher(name));
        assert_eq!(one.name(), "x");
        let shows = |queued: usize, closed: usize| {
            let page = page(&metrics);
            let label = format!("{{repository=\"{OTHER_REPOSITORIES}\"}}");
            assert_line(&page, &format!("tandem_publish_queued{label} {queued}"));
            assert_line(
                &page,
                &format!("tandem_publish_lane_closed{label} {closed}"),
            );
        };
        one.lane(5, true);
        other.lane(2, false);
        shows(7, 1);
        other.lane(1, false);
        shows(6, 1);
        drop(one);
        shows(1, 0);
    }

    #[test]
    fn a_group_in_progress_shows_its_age_when_somebody_looks() {
        let metrics = Metrics::default();
        let names: Vec<_> = (0..MAX_REPOSITORY_LABELS + 2)
            .map(|index| format!("r{index}"))
            .collect();
        let publishers: Vec<_> = names.iter().map(|name| metrics.publisher(name)).collect();
        let shows = |label: &str, age: u64| {
            let line = format!("tandem_publish_group_age_seconds{{repository=\"{label}\"}} {age}");
            assert_line(&page(&metrics), &line);
        };
        let ago = |seconds| Instant::now().checked_sub(Duration::from_secs(seconds));
        shows("r0", 0);
        shows(OTHER_REPOSITORIES, 0);
        publishers[0].group(ago(70));
        publishers[MAX_REPOSITORY_LABELS].group(ago(90));
        publishers[MAX_REPOSITORY_LABELS + 1].group(ago(80));
        shows("r0", 70);
        shows("r1", 0);
        shows(OTHER_REPOSITORIES, 90);
        publishers[0].group(None);
        publishers[MAX_REPOSITORY_LABELS].group(None);
        shows("r0", 0);
        shows(OTHER_REPOSITORIES, 80);
        publishers[MAX_REPOSITORY_LABELS + 1].group(None);
        shows(OTHER_REPOSITORIES, 0);
    }

    #[test]
    fn the_wait_for_a_body_is_measured() {
        let metrics = Metrics::default();
        metrics.body_waited(Duration::from_millis(1500));
        assert_line(
            &page(&metrics),
            "tandem_body_admission_wait_seconds_sum 1.5",
        );
    }

    #[test]
    fn concurrent_pages_do_not_mix_their_samples() {
        let metrics = Metrics::default();
        std::thread::scope(|scope| {
            for n in 1..=4 {
                let metrics = &metrics;
                scope.spawn(move || {
                    for _ in 0..200 {
                        let page = metrics.render(HostSample {
                            ready: true,
                            resident_engines: n,
                            resident_engines_limit: n,
                            staged_bytes: n,
                            staged_bytes_limit: n,
                            cache_used_bytes: n as u64,
                            ..HostSample::default()
                        });
                        for name in ["resident_engines", "staged_bytes", "cache_used_bytes"] {
                            assert_line(&page, &format!("tandem_{name} {n}"));
                        }
                    }
                });
            }
        });
    }
}
