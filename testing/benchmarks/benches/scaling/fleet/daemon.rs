use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::{self, Receiver};

use super::*;

pub(super) struct Daemon {
    child: Child,
    root: PathBuf,
    staged: PathBuf,
    out: Receiver<Line>,
    err: Receiver<Line>,
}

type Line = (Instant, String);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn lines(pipe: impl Read + Send + 'static) -> Receiver<Line> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let _ = tx.send((Instant::now(), line));
        }
    });
    rx
}

impl Daemon {
    pub(super) fn start(dir: &Path, url: &str, name: &str) -> Result<Self> {
        let home = isolated_home(dir)?;
        let root = dir.join("checkout");
        let clone = run_tandem(
            dir,
            &["clone", url, "checkout", "--workspace", name],
            &home,
            &[],
        )?;
        ensure_ok(&clone, "clone")?;
        ensure_ok(&run_tandem(&root, &["new", "main"], &home, &[])?, "new")?;
        let mut cmd = Command::new(tandem_bin_path());
        isolate_env(&mut cmd, &home);
        let mut child = cmd
            .current_dir(&root)
            .args(["daemon", ".", "--debounce-ms", "100"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let err = lines(child.stderr.take().unwrap());
        let out = lines(child.stdout.take().unwrap());
        let staged = dir.join("staged");
        let daemon = Self {
            child,
            root,
            staged,
            out,
            err,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (_, line) = daemon
                .err
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("waiting for daemon watcher")?;
            if line.starts_with("watching ") {
                break;
            }
        }
        Ok(daemon)
    }

    pub(super) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The warnings that it printed before `end`.
    pub(super) fn warnings(&self, end: Instant) -> Vec<String> {
        self.err
            .try_iter()
            .filter(|(at, line)| *at < end && line.starts_with("warning: "))
            .map(|(_, line)| line)
            .collect()
    }

    pub(super) fn save(&self, edit: Edit, deadline: Instant) -> Result<String> {
        // All files of the edit appear at once. A daemon that saw a part of
        // them would report a save that is not the whole edit.
        fs::create_dir(&self.staged)?;
        for file in edit.files() {
            fs::write(self.staged.join(file.to_string()), edit.bytes(file))?;
        }
        let place = self.root.join(edit.dir());
        fs::create_dir_all(place.parent().unwrap())?;
        fs::rename(&self.staged, place)?;
        loop {
            let (_, line) = self
                .out
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            if line.starts_with("published op=") {
                return Ok(line
                    .split_whitespace()
                    .find_map(|s| s.strip_prefix("commit="))
                    .context("daemon omitted commit")?
                    .to_owned());
            }
        }
    }
}
