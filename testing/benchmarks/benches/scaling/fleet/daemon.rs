use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::{self, Receiver};

use super::*;

pub(super) struct Daemon {
    child: Child,
    root: PathBuf,
    out: Receiver<String>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn lines(pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let _ = tx.send(line);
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
        let daemon = Self { child, root, out };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let line = err
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("waiting for daemon watcher")?;
            if line.starts_with("watching ") {
                break;
            }
        }
        Ok(daemon)
    }

    pub(super) fn save(&self, edit: Edit, deadline: Instant) -> Result<String> {
        fs::create_dir_all(self.root.join(format!("agent-{}", edit.agent)))?;
        for file in edit.files() {
            fs::write(self.root.join(edit.path(file)), edit.bytes(file))?;
        }
        loop {
            let line = self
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
