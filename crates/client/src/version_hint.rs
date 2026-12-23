//! The version of the heads that a save expects, without asking for it.
//!
//! It is a hint: with a wrong one, the server refuses the save and names the
//! right version. A hint that is too old costs one more request per save.
//!
//! The file is a best effort between processes. They do not lock it, so one can
//! write an older version over a newer one, or remove it. That cannot harm the
//! heads: the server compares the version when it takes a save.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The newest version that the processes of a workspace have seen.
pub(crate) struct VersionHint {
    /// Shared with the other processes. `None` keeps the hint in this one.
    file: Option<PathBuf>,
    newest: Mutex<Option<u64>>,
}

impl VersionHint {
    pub(crate) fn new(file: Option<PathBuf>) -> Self {
        let newest = Mutex::new(file.as_deref().and_then(load));
        Self { file, newest }
    }

    pub(crate) fn get(&self) -> Option<u64> {
        *self.newest.lock().expect("version hint lock")
    }

    /// Answers can overtake each other, so an older version changes nothing.
    pub(crate) fn observe(&self, version: u64) {
        // Held until the file is written: two threads must not write in the
        // wrong order.
        let mut newest = self.newest.lock().expect("version hint lock");
        if newest.is_some_and(|known| known >= version) {
            return;
        }
        // Another process may have seen a later one.
        let shared = self.file.as_deref().and_then(load);
        *newest = shared.max(Some(version));
        if let Some(file) = self.file.as_deref().filter(|_| shared < *newest) {
            if let Err(error) = std::fs::write(file, version.to_string()) {
                tracing::debug!(path = %file.display(), %error, "failed to persist the heads version");
            }
        }
    }

    /// Start again after the hint was wrong. Only this lets it go back, which
    /// a restored server needs.
    pub(crate) fn forget(&self) {
        let mut newest = self.newest.lock().expect("version hint lock");
        *newest = None;
        let Some(file) = &self.file else { return };
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::debug!(path = %file.display(), %error, "failed to clear the heads version");
            }
            _ => {}
        }
    }
}

fn load(file: &Path) -> Option<u64> {
    std::fs::read_to_string(file).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[derive(Debug, Clone)]
    enum Step {
        /// One of the two processes gets an answer, in any order.
        Observe(bool, u64),
        Forget(bool),
        Restart(bool),
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            8 => (any::<bool>(), 0..20u64).prop_map(|(at, version)| Step::Observe(at, version)),
            1 => any::<bool>().prop_map(Step::Forget),
            1 => any::<bool>().prop_map(Step::Restart),
        ]
    }

    proptest! {
        #[test]
        fn an_older_answer_never_replaces_a_newer_one(
            steps in proptest::collection::vec(step(), 1..30),
        ) {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("version");
            let open = || VersionHint::new(Some(file.clone()));
            let mut processes = [open(), open()];
            for step in steps {
                let before = [processes[0].get(), processes[1].get()];
                let shared = load(&file);
                match step {
                    Step::Observe(at, version) => {
                        let at = usize::from(at);
                        processes[at].observe(version);
                        prop_assert!(processes[at].get() >= before[at].max(Some(version)));
                        prop_assert!(load(&file) >= shared);
                        // What it did not know yet, the other process also gets.
                        if before[at] < Some(version) {
                            prop_assert_eq!(processes[at].get(), shared.max(Some(version)));
                            prop_assert_eq!(load(&file), shared.max(Some(version)));
                        }
                    }
                    Step::Forget(at) => {
                        processes[usize::from(at)].forget();
                        prop_assert_eq!(processes[usize::from(at)].get(), None);
                        prop_assert_eq!(load(&file), None);
                    }
                    Step::Restart(at) => {
                        processes[usize::from(at)] = open();
                        prop_assert_eq!(processes[usize::from(at)].get(), shared);
                    }
                }
            }
        }
    }

    #[test]
    fn a_hint_without_a_file_stays_in_the_process() {
        let hint = VersionHint::new(None);
        hint.observe(4);
        hint.observe(3);
        assert_eq!(hint.get(), Some(4));
        hint.forget();
        assert_eq!(hint.get(), None);
    }

    #[test]
    fn a_damaged_file_is_no_hint() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("version");
        std::fs::write(&file, "not-a-version").unwrap();
        let hint = VersionHint::new(Some(file.clone()));
        assert_eq!(hint.get(), None);
        hint.observe(42);
        assert_eq!(std::fs::read(&file).unwrap(), b"42");
    }
}
