//! What the processes of a run take from this machine. The agents share it with
//! the server, so a run can end at their limit and not at the server's.

use jj_tandem_benchmarks::{machine_ticks, proc_field, process_ticks};

use super::*;

/// Linux reports processor time in these units on every architecture.
const TICKS_PER_SECOND: f64 = 100.;

pub(super) struct Pids {
    pub server: u32,
    pub daemons: Vec<u32>,
}

#[derive(Clone, Copy)]
pub(super) struct Ticks {
    at: Instant,
    server: u64,
    daemons: u64,
    harness: u64,
    machine: u64,
}

/// Processors in use on average, in cores.
#[derive(Clone, Copy, Serialize)]
pub(super) struct Cores {
    pub server: f64,
    pub daemons: f64,
    /// HTTP agents, their proxy, and the S3 double of the `latency` backend.
    pub harness: f64,
    pub others: f64,
}

fn proc(path: impl std::fmt::Display) -> String {
    fs::read_to_string(format!("/proc/{path}")).unwrap_or_default()
}

fn ticks(pid: impl std::fmt::Display) -> u64 {
    process_ticks(&proc(format!("{pid}/stat"))).unwrap_or_default()
}

impl Pids {
    pub fn ticks(&self) -> Ticks {
        Ticks {
            at: Instant::now(),
            server: ticks(self.server),
            daemons: self.daemons.iter().map(ticks).sum(),
            harness: ticks("self"),
            machine: machine_ticks(&proc("stat")).unwrap_or_default(),
        }
    }
}

impl Ticks {
    pub fn cores_since(self, before: Self) -> Cores {
        let seconds = (self.at - before.at).as_secs_f64();
        let cores =
            |now: u64, then: u64| now.saturating_sub(then) as f64 / TICKS_PER_SECOND / seconds;
        let [server, daemons, harness] = [
            cores(self.server, before.server),
            cores(self.daemons, before.daemons),
            cores(self.harness, before.harness),
        ];
        let machine = cores(self.machine, before.machine);
        Cores {
            server,
            daemons,
            harness,
            others: (machine - server - daemons - harness).max(0.),
        }
    }
}

/// The size of one process. Its share of a page that several processes use is
/// a part of that page.
#[derive(Clone, Copy, Serialize)]
pub(super) struct Size {
    pub memory_kib: u64,
    pub threads: u64,
    pub files: u64,
}

pub(super) fn size(pid: u32) -> Option<Size> {
    Some(Size {
        memory_kib: proc_field(&proc(format!("{pid}/smaps_rollup")), "Pss")?,
        threads: proc_field(&proc(format!("{pid}/status")), "Threads")?,
        files: fs::read_dir(format!("/proc/{pid}/fd")).ok()?.count() as u64,
    })
}

/// The median and the largest of each number.
pub(super) fn sizes(pids: &[u32]) -> Option<[Size; 2]> {
    let all: Vec<_> = pids.iter().filter_map(|pid| size(*pid)).collect();
    let at = |place: usize| {
        let pick = |number: fn(&Size) -> u64| {
            let mut numbers: Vec<_> = all.iter().map(number).collect();
            numbers.sort_unstable();
            numbers.get(place).copied()
        };
        Some(Size {
            memory_kib: pick(|size| size.memory_kib)?,
            threads: pick(|size| size.threads)?,
            files: pick(|size| size.files)?,
        })
    };
    Some([at(all.len() / 2)?, at(all.len().checked_sub(1)?)?])
}
