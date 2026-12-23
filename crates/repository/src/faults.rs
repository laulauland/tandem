//! The seam a test drives the server's failure paths through.
//!
//! These used to be environment variables, read fresh at each call site. That
//! only worked because every test ran the server as its own process: an
//! environment variable is process-wide, so two servers in one address space
//! could not be given different faults, and a generator could not change one
//! between two steps of a schedule.
//!
//! So the faults are a value now. A server holds one, the binary holds an inert
//! one, and the simulation harness holds the one it is currently driving. That
//! is what lets a seeded schedule pick a fault per step and replay it exactly.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// How many head reconciles a spawned server should degrade. See
/// [`FaultPoints::fail_reconciles`].
const FAIL_RECONCILES_ENV: &str = "TANDEM_TEST_FAIL_RECONCILES";

fn env_count(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// A point in the publish path where a test may cut the server off.
///
/// The list is the whole path, not a sample of it: a group writes its WAL
/// entries, compare-and-swaps the index, applies the heads locally, records the
/// metadata, and answers. So five windows name every gap there is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CrashWindow {
    /// Nothing is durable yet.
    BeforeWalWrite,
    /// The WAL entry is in the bucket; the index still names the old heads.
    AfterWalWrite,
    /// The index committed; the local repo has not applied the operation.
    AfterIndexWrite,
    /// The operation is a local head; the metadata still holds the old version.
    AfterLocalApply,
    /// Everything is recorded, and nobody has the answer yet.
    AfterMetadataWrite,
    /// A compaction has written the new objects, and nothing says where.
    AfterSegmentWrite,
    /// A compaction has written all files that its manifest is to name.
    BeforeManifestWrite,
    /// The bucket has the new checkpoint; this host serves from the old one.
    AfterManifestWrite,
    /// A compaction has deleted one of the files that nobody needs now.
    DuringSweep,
}

impl CrashWindow {
    /// The windows of a compaction, in order.
    pub const COMPACTION: [CrashWindow; 4] = [
        CrashWindow::AfterSegmentWrite,
        CrashWindow::BeforeManifestWrite,
        CrashWindow::AfterManifestWrite,
        CrashWindow::DuringSweep,
    ];

    /// The windows of a publish, in order.
    pub const ALL: [CrashWindow; 5] = [
        CrashWindow::BeforeWalWrite,
        CrashWindow::AfterWalWrite,
        CrashWindow::AfterIndexWrite,
        CrashWindow::AfterLocalApply,
        CrashWindow::AfterMetadataWrite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CrashWindow::BeforeWalWrite => "before-wal-write",
            CrashWindow::AfterWalWrite => "after-wal-write",
            CrashWindow::AfterIndexWrite => "after-index-write",
            CrashWindow::AfterLocalApply => "after-local-apply",
            CrashWindow::AfterMetadataWrite => "after-metadata-write",
            CrashWindow::AfterSegmentWrite => "after-segment-write",
            CrashWindow::BeforeManifestWrite => "before-manifest-write",
            CrashWindow::AfterManifestWrite => "after-manifest-write",
            CrashWindow::DuringSweep => "during-sweep",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The process dies.
    Crash,
    /// One step returns an error.
    Fail,
}

/// The faults one server is currently under. Every field is inert by default,
/// so a server built without a test behind it behaves exactly as it always has.
#[derive(Default)]
pub struct FaultPoints {
    /// Index writes still to be answered with a synthetic CAS conflict.
    index_cas_conflicts: AtomicU64,
    /// Where the next publish should stop, if anywhere, and how.
    stop: Mutex<Option<(CrashWindow, Stop)>>,
    /// Whether a crash has already fired. A crashed process answers nothing,
    /// so neither does a halted server.
    halted: AtomicBool,
    /// Whether writing a derived op head's WAL entry should fail.
    fail_derived_head_wal: AtomicBool,
    /// WAL entry writes still to be answered with a synthetic bucket failure.
    wal_write_failures: AtomicU64,
    /// Index writes rejected before committing, after the WAL has been stored.
    index_write_failures: AtomicU64,
    /// Which index write from now gets no reply; 0 is none.
    lost_index_reply: AtomicU64,
    /// Whether the next manifest write gets no reply.
    lost_manifest_reply: AtomicBool,
    /// Head reconciles still to be answered by leaving the heads unmerged.
    reconcile_failures: AtomicU64,
    /// The step of a publish group after which the server panics, and how many
    /// groups pass it before.
    panic_after: Mutex<Option<(&'static str, u32)>>,
    wal_gate: (Mutex<WalGate>, Condvar),
    object_gate: (Mutex<WalGate>, Condvar),
    replay_apply_gate: (Mutex<WalGate>, Condvar),
    compaction_gate: (Mutex<WalGate>, Condvar),
    replay_apply_failures: AtomicU64,
}

#[derive(Default)]
struct WalGate {
    armed: bool,
    entered: bool,
    released: bool,
}

/// Take one of the faults that are left, and return how many there were. Several
/// threads can ask at the same time.
fn take_one(left: &AtomicU64) -> Option<u64> {
    left.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
        left.checked_sub(1)
    })
    .ok()
}

impl FaultPoints {
    /// Hold exactly the next WAL write until [`Self::release_wal_write`].
    pub fn hold_next_wal_write(&self) {
        let mut gate = self.wal_gate.0.lock().unwrap();
        // A write that was released must leave before the gate closes again.
        while gate.entered && gate.released {
            gate = self.wal_gate.1.wait(gate).unwrap();
        }
        *gate = WalGate {
            armed: true,
            entered: false,
            released: false,
        };
    }

    pub fn wait_for_held_wal_write(&self) {
        let mut gate = self.wal_gate.0.lock().unwrap();
        while !gate.entered {
            gate = self.wal_gate.1.wait(gate).unwrap();
        }
    }

    pub fn release_wal_write(&self) {
        let mut gate = self.wal_gate.0.lock().unwrap();
        gate.released = true;
        self.wal_gate.1.notify_all();
    }

    /// Release the held WAL write and hold the one after it. In two calls, the
    /// next write could pass between them.
    pub fn release_wal_write_and_hold_next(&self) {
        let mut gate = self.wal_gate.0.lock().unwrap();
        assert!(gate.entered, "no WAL write is held");
        gate.armed = true;
        gate.released = true;
        self.wal_gate.1.notify_all();
        while gate.released {
            gate = self.wal_gate.1.wait(gate).unwrap();
        }
    }

    pub(super) fn hold_wal_write_if_armed(&self) {
        let mut gate = self.wal_gate.0.lock().unwrap();
        if !gate.armed {
            return;
        }
        gate.armed = false;
        gate.entered = true;
        self.wal_gate.1.notify_all();
        while !gate.released {
            gate = self.wal_gate.1.wait(gate).unwrap();
        }
        gate.entered = false;
        gate.released = false;
        self.wal_gate.1.notify_all();
    }

    pub fn hold_next_object_write(&self) {
        let mut gate = self.object_gate.0.lock().unwrap();
        *gate = WalGate {
            armed: true,
            entered: false,
            released: false,
        };
    }

    pub fn wait_for_held_object_write(&self) {
        let mut gate = self.object_gate.0.lock().unwrap();
        while !gate.entered {
            gate = self.object_gate.1.wait(gate).unwrap();
        }
    }

    pub fn release_object_write(&self) {
        let mut gate = self.object_gate.0.lock().unwrap();
        gate.released = true;
        self.object_gate.1.notify_all();
    }

    pub(super) fn hold_object_write_if_armed(&self) {
        let mut gate = self.object_gate.0.lock().unwrap();
        if !gate.armed {
            return;
        }
        gate.armed = false;
        gate.entered = true;
        self.object_gate.1.notify_all();
        while !gate.released {
            gate = self.object_gate.1.wait(gate).unwrap();
        }
    }

    /// Pause after one WAL entry has been applied locally but before the
    /// bucket index can be adopted. Used by replacement recovery drills.
    pub fn hold_next_replay_apply(&self) {
        let mut gate = self.replay_apply_gate.0.lock().unwrap();
        *gate = WalGate {
            armed: true,
            entered: false,
            released: false,
        };
    }

    pub fn wait_for_held_replay_apply(&self) {
        let mut gate = self.replay_apply_gate.0.lock().unwrap();
        while !gate.entered {
            gate = self.replay_apply_gate.1.wait(gate).unwrap();
        }
    }

    pub fn release_replay_apply(&self) {
        let mut gate = self.replay_apply_gate.0.lock().unwrap();
        gate.released = true;
        self.replay_apply_gate.1.notify_all();
    }

    pub(super) fn hold_replay_apply_if_armed(&self) {
        let mut gate = self.replay_apply_gate.0.lock().unwrap();
        if !gate.armed {
            return;
        }
        gate.armed = false;
        gate.entered = true;
        self.replay_apply_gate.1.notify_all();
        while !gate.released {
            gate = self.replay_apply_gate.1.wait(gate).unwrap();
        }
    }

    /// Pause a compaction between its cut and its swap.
    pub fn hold_next_compaction(&self) {
        let mut gate = self.compaction_gate.0.lock().unwrap();
        *gate = WalGate {
            armed: true,
            entered: false,
            released: false,
        };
    }

    pub fn wait_for_held_compaction(&self) {
        let mut gate = self.compaction_gate.0.lock().unwrap();
        while !gate.entered {
            gate = self.compaction_gate.1.wait(gate).unwrap();
        }
    }

    pub fn release_compaction(&self) {
        let mut gate = self.compaction_gate.0.lock().unwrap();
        gate.released = true;
        self.compaction_gate.1.notify_all();
    }

    pub(super) fn hold_compaction_if_armed(&self) {
        let mut gate = self.compaction_gate.0.lock().unwrap();
        if !gate.armed {
            return;
        }
        gate.armed = false;
        gate.entered = true;
        self.compaction_gate.1.notify_all();
        while !gate.released {
            gate = self.compaction_gate.1.wait(gate).unwrap();
        }
    }

    /// Lose the reply to the next manifest write: the bucket has the new
    /// checkpoint, and the server sees only a broken connection.
    pub fn lose_manifest_reply(&self) {
        self.lost_manifest_reply.store(true, Ordering::Relaxed);
    }

    pub(super) fn take_lost_manifest_reply(&self) -> bool {
        self.lost_manifest_reply.swap(false, Ordering::Relaxed)
    }

    /// Fail recovery after applying a WAL entry but before adopting the index.
    pub fn fail_after_replay_apply(&self, count: u64) {
        self.replay_apply_failures.store(count, Ordering::Relaxed);
    }

    pub(super) fn take_replay_apply_failure(&self) -> bool {
        take_one(&self.replay_apply_failures).is_some()
    }
    /// Reject the next index writes while leaving the server running, allowing
    /// another workspace to publish after the failed caller abandons its work.
    pub fn fail_index_writes(&self, count: u64) {
        self.index_write_failures.store(count, Ordering::Relaxed);
    }

    pub(super) fn take_index_write_failure(&self) -> bool {
        take_one(&self.index_write_failures).is_some()
    }

    /// Lose the reply to the `nth` index write from now, counted from 1: the
    /// bucket has its new state, and the server sees only a broken connection.
    /// 0 disarms this.
    pub fn lose_index_reply(&self, nth: u64) {
        self.lost_index_reply.store(nth, Ordering::Relaxed);
    }

    pub(super) fn take_lost_index_reply(&self) -> bool {
        take_one(&self.lost_index_reply) == Some(1)
    }

    /// A fault set that does nothing — what the binary always runs with.
    pub fn inert() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A fault set seeded from the environment.
    ///
    /// The seam stays a value: this reads the environment once, when a server
    /// process starts, and no call site ever reads it again. What it buys is
    /// the one case a value cannot reach — a `tandem serve` that a test
    /// spawned, where nothing in the test's address space holds a handle to
    /// arm. A test that runs the server in-process arms the value directly and
    /// never sets these.
    pub fn from_environment() -> Arc<Self> {
        let faults = Self::default();
        if let Some(count) = env_count(FAIL_RECONCILES_ENV) {
            faults.fail_reconciles(count);
        }
        Arc::new(faults)
    }

    // ── Index CAS conflicts ──

    /// Force the next `count` index writes to look like CAS conflicts, so the
    /// retryable path can be exercised without a second real writer.
    pub fn set_index_cas_conflicts(&self, count: u64) {
        self.index_cas_conflicts.store(count, Ordering::Relaxed);
    }

    pub(super) fn take_index_cas_conflict(&self) -> bool {
        let Some(remaining) = take_one(&self.index_cas_conflicts) else {
            return false;
        };
        tracing::warn!(remaining, "injecting an index CAS conflict");
        true
    }

    // ── A bucket that refuses a WAL entry ──

    /// Make the next `count` WAL entry writes fail, as a bucket answering 500
    /// would.
    pub fn fail_wal_writes(&self, count: u64) {
        self.wal_write_failures.store(count, Ordering::Relaxed);
    }

    pub(super) fn take_wal_write_failure(&self) -> bool {
        let Some(remaining) = take_one(&self.wal_write_failures) else {
            return false;
        };
        tracing::warn!(remaining, "injecting a WAL write failure");
        true
    }

    // ── A reconcile that leaves the heads unmerged ──

    /// Make the next `count` head reconciles degrade the way the code already
    /// documents they may: the heads that were about to be merged are handed
    /// back as they are.
    ///
    /// This is not a hypothetical path. `settle_heads` returns the unmerged set
    /// whenever it cannot read an operation, cannot walk the operation parents,
    /// or cannot write the merge.
    /// What the fault buys is the state that leaves behind: two sibling heads
    /// that outlive the publish that made them, and the next merge of them,
    /// wherever it happens, deciding a workspace's fate.
    pub fn fail_reconciles(&self, count: u64) {
        self.reconcile_failures.store(count, Ordering::Relaxed);
    }

    pub(super) fn take_reconcile_failure(&self) -> bool {
        let Some(remaining) = take_one(&self.reconcile_failures) else {
            return false;
        };
        tracing::warn!(remaining, "injecting a reconcile failure");
        true
    }

    // ── A merge that cannot be stored ──

    /// Make the server fail to store each merge operation that it makes itself.
    /// The client did not ask for the merge, so the failure must never reach it.
    pub fn fail_derived_head_wal(&self, fail: bool) {
        self.fail_derived_head_wal.store(fail, Ordering::Relaxed);
    }

    pub(super) fn derived_head_wal_fault(&self) -> Option<anyhow::Error> {
        if !self.fail_derived_head_wal.load(Ordering::Relaxed) {
            return None;
        }
        Some(anyhow::anyhow!(
            "injected failure while storing a derived op head"
        ))
    }

    // ── Crashes ──

    /// Stop the next publish at `window`. The server halts there: it answers
    /// nothing afterwards, which is what a dead process does.
    pub fn crash_at(&self, window: Option<CrashWindow>) {
        self.stop_next(window.map(|window| (window, Stop::Crash)));
        self.halted.store(false, Ordering::Relaxed);
    }

    /// Fail the next publish at `window`, as a full or broken local disk would.
    /// The server goes on.
    pub fn fail_at(&self, window: Option<CrashWindow>) {
        self.stop_next(window.map(|window| (window, Stop::Fail)));
    }

    fn stop_next(&self, stop: Option<(CrashWindow, Stop)>) {
        *self.stop.lock().expect("fault lock") = stop;
    }

    /// Panic once, when a publish group has done the work of this step and
    /// before anybody hears of it. `groups` others pass first. The names are
    /// those of the metrics: `plan`, `store`, `write`, `read`, `apply`.
    pub fn panic_after(&self, step: &'static str, groups: u32) {
        *self.panic_after.lock().expect("fault lock") = Some((step, groups));
    }

    pub(super) fn panic_if_armed(&self, step: &str) {
        let is_due = {
            let mut armed = self.panic_after.lock().expect("fault lock");
            match armed.as_mut() {
                Some((at, 0)) if *at == step => armed.take().is_some(),
                Some((at, groups)) if *at == step => {
                    *groups -= 1;
                    false
                }
                _ => false,
            }
        };
        if is_due {
            panic!("injected panic after the {step} step");
        }
    }

    /// Whether an armed crash has fired.
    pub fn halted(&self) -> bool {
        self.halted.load(Ordering::Relaxed)
    }

    /// Fire, if this is the armed window. The error stands in for the failed
    /// step, or for the connection failure a client sees when the server dies
    /// mid-request.
    pub(super) fn stop_at(&self, window: CrashWindow) -> anyhow::Result<()> {
        let fired = self
            .stop
            .lock()
            .expect("fault lock")
            .take_if(|(armed, _)| *armed == window);
        let Some((_, stop)) = fired else {
            return Ok(());
        };
        self.halted.store(stop == Stop::Crash, Ordering::Relaxed);
        tracing::warn!(window = window.as_str(), ?stop, "injected stop");
        anyhow::bail!("the server stopped at the {} window", window.as_str())
    }

    /// Refuse to serve once a crash has fired.
    pub(super) fn refuse_if_halted(&self) -> anyhow::Result<()> {
        if self.halted() {
            anyhow::bail!("the server has stopped");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The entries of a group are written by several threads.
    #[test]
    fn no_fault_is_taken_twice() {
        let left = AtomicU64::new(1000);
        let taken = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    while take_one(&left).is_some() {
                        taken.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(taken.into_inner(), 1000);
        assert_eq!(left.into_inner(), 0);
    }

    #[test]
    fn wal_gate_holds_only_one_operation_and_does_not_block_another_repository() {
        let faults = Arc::new(FaultPoints::default());
        faults.hold_next_wal_write();
        let blocked_faults = faults.clone();
        let blocked = std::thread::spawn(move || blocked_faults.hold_wal_write_if_armed());
        faults.wait_for_held_wal_write();

        let other_faults = faults.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            other_faults.hold_wal_write_if_armed();
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("an unrelated repository must pass the consumed gate");
        faults.release_wal_write();
        blocked.join().unwrap();
        other.join().unwrap();
    }
}
