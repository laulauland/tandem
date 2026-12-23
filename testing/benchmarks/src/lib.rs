//! Reproducible edits and arrival times for the scaling fleet.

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
    // every acknowledged byte must survive in the recovered workspace tip.
    pub fn path(self, file: u64) -> String {
        format!("agent-{}/{}-{file}", self.agent, self.round)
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
