//! Reproducible edits and arrival times for the scaling fleet, and the reading
//! of what it cost.

use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Save,
    Land,
    Read,
}

#[derive(Clone, Copy, Debug)]
pub struct Edit {
    pub seed: u64,
    pub agent: u64,
    pub round: u64,
}

impl Edit {
    pub fn new(seed: u64, agent: u64, round: u64) -> Self {
        Self { seed, agent, round }
    }

    // SplitMix64. A slow agent never changes anyone else's random stream.
    fn draw(self) -> u64 {
        let mut x = self.seed ^ (self.agent << 32) ^ self.round;
        x = x.wrapping_add(0x9e3779b97f4a7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }

    pub fn after_save(self) -> Kind {
        match self.draw() % 10 {
            0 | 1 => Kind::Land,
            2 | 3 => Kind::Read,
            _ => Kind::Save,
        }
    }

    pub fn files(self) -> std::ops::Range<u64> {
        0..1 + (self.draw() >> 32) % 3
    }

    pub fn name(self) -> String {
        format!("agent-{}-save-{}", self.agent, self.round)
    }

    // Snapshots rewrite the working copy. Give each edit permanent paths so
    // every acknowledged byte must survive in the recovered workspace tip. A
    // directory for each edit lets a daemon see all of its files at once.
    pub fn dir(self) -> String {
        format!("agent-{}/{}", self.agent, self.round)
    }

    pub fn path(self, file: u64) -> String {
        format!("{}/{file}", self.dir())
    }

    pub fn bytes(self, file: u64) -> Vec<u8> {
        format!("seed {} {} file {file}\n", self.seed, self.name()).into_bytes()
    }

    pub fn check(self, file: u64, actual: &[&[u8]]) -> Result<(), String> {
        let problem = match actual {
            [] => "lost",
            [bytes] if *bytes == self.bytes(file) => return Ok(()),
            [_] => "changed",
            _ => "duplicated",
        };
        Err(format!(
            "seed {} {problem} {} file {file}",
            self.seed,
            self.name()
        ))
    }
}

// One FIFO per workspace. Slots continue arriving while the owner is busy.
pub fn due(agent: u64, agents: u64, slot: u64, rate: u64) -> Duration {
    Duration::from_secs_f64((agent + slot * agents) as f64 / rate as f64)
}

pub fn offered(agent: u64, agents: u64, seconds: u64, rate: u64) -> u64 {
    (seconds * rate).saturating_sub(agent).div_ceil(agents)
}

/// The sum of the counters called `name` on a `/metrics` page, by the value of
/// `label`. A counter without that label is left out.
pub fn sum_by(page: &str, name: &str, label: &str) -> BTreeMap<String, u64> {
    let mut sums = BTreeMap::new();
    for line in page.lines() {
        let Some((series, value)) = line.rsplit_once(' ') else {
            continue;
        };
        let Some(labels) = series
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('{'))
        else {
            continue;
        };
        let found = labels
            .split(&format!("{label}=\""))
            .nth(1)
            .and_then(|rest| rest.split('"').next());
        if let (Some(found), Ok(value)) = (found, value.parse::<f64>()) {
            *sums.entry(found.to_owned()).or_default() += value as u64;
        }
    }
    sums
}

/// User and system time in clock ticks, from `/proc/<pid>/stat`.
pub fn process_ticks(stat: &str) -> Option<u64> {
    // The program name can contain spaces and brackets.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let mut next = || fields.next()?.parse::<u64>().ok();
    Some(next()? + next()?)
}

/// Time of all processors that was not idle, in clock ticks, from `/proc/stat`.
pub fn machine_ticks(stat: &str) -> Option<u64> {
    let fields: Vec<u64> = stat
        .lines()
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace()
        .map_while(|field| field.parse().ok())
        .collect();
    // user nice system idle iowait irq softirq steal; the rest is in `user`.
    let idle = fields.get(3)? + fields.get(4)?;
    Some(fields.iter().take(8).sum::<u64>() - idle)
}

/// The number in a `Name:   123 kB` line of a `/proc` file.
pub fn proc_field(text: &str, name: &str) -> Option<u64> {
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?;
    line.split_whitespace().next()?.parse().ok()
}
