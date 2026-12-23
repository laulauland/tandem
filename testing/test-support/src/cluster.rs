//! One tandem server, in this process.
//!
//! The simulation needs to stop a server between two named points of a publish
//! and start it again over the same repo and the same bucket. A subprocess
//! could do that, but only for the crash points a command-line flag exposes,
//! and only at the cost of a process spawn per step. Holding the `Server` here
//! makes every window reachable and every schedule cheap enough to run
//! hundreds of.

use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering::Relaxed};
use std::sync::Arc;

use anyhow::{Context, Result};
use jj_tandem_repository::FaultPoints;
use jj_tandem_server::Server;
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub struct Cluster {
    /// Everything this cluster owns on disk. Dropped last.
    root: TempDir,
    /// The server's repo — the materialized copy, not the durable one.
    pub repo: PathBuf,
    /// The bucket: the durable copy, and what a restart recovers from.
    pub bucket: PathBuf,
    /// Where clients reach the server. Stable across a restart.
    pub addr: String,
    /// The faults this server is under. Shared with every restart of it.
    pub faults: Arc<FaultPoints>,
    runtime: Runtime,
    running: Option<Running>,
}

struct Running {
    drain: oneshot::Sender<()>,
    serve: JoinHandle<()>,
}

impl Cluster {
    /// A started server with an empty repo and an empty bucket.
    pub fn start() -> Result<Self> {
        super::isolate_process_environment();

        let root = tempfile::tempdir().context("create cluster directory")?;
        let repo = root.path().join("server-repo");
        let bucket = root.path().join("bucket");
        std::fs::create_dir_all(&bucket).context("create bucket directory")?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .context("build the server runtime")?;

        let mut cluster = Self {
            root,
            repo,
            bucket,
            addr: "127.0.0.1:0".to_string(),
            faults: FaultPoints::inert(),
            runtime,
            running: None,
        };
        cluster.boot()?;
        Ok(cluster)
    }

    pub fn workspace_root(&self) -> &Path {
        self.root.path()
    }

    /// Bring a server up over the existing repo and bucket.
    fn boot(&mut self) -> Result<()> {
        let repository = jj_tandem_repository::Repository::new_with_faults(
            &super::test_settings()?,
            self.repo.clone(),
            Some(&self.bucket.to_string_lossy()),
            Arc::clone(&self.faults),
        )
        .context("start the in-process server")?;
        let server = Server::from_repository(repository, jj_tandem_server::AuthMode::None);

        let app = jj_tandem_server::router(Arc::new(server));

        let std_listener = bind(&self.addr)?;
        self.addr = std_listener.local_addr()?.to_string();
        std_listener.set_nonblocking(true)?;

        let (drain, drain_rx) = oneshot::channel::<()>();
        let guard = self.runtime.enter();
        let listener = tokio::net::TcpListener::from_std(std_listener)?;
        drop(guard);

        let serve = self.runtime.spawn(async move {
            let served = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = drain_rx.await;
                })
                .into_future()
                .await;
            if let Err(err) = served {
                eprintln!("in-process server stopped: {err}");
            }
        });

        self.running = Some(Running { drain, serve });
        Ok(())
    }

    /// Take the server away, as a dead process would.
    pub fn stop(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        let _ = running.drain.send(());
        let _ = self.runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), running.serve).await
        });
    }

    /// What happens after a crash: a new process over the same durable state,
    /// with no fault armed, because a fault is a thing a test does to one run.
    pub fn restart(&mut self) -> Result<()> {
        self.stop();
        self.faults.crash_at(None);
        self.boot()
    }

    /// A restart that keeps nothing but the bucket.
    ///
    /// A warm restart reuses the materialized repo, so an object that reached
    /// the server's disk but never reached a WAL entry stays readable and the
    /// gap stays invisible. Throwing the disk away is what makes the WAL the
    /// only source of the answer — which is what the design doc says it is.
    pub fn cold_restart(&mut self) -> Result<()> {
        self.stop();
        self.faults.crash_at(None);
        std::fs::remove_dir_all(&self.repo)
            .with_context(|| format!("remove the server repo at {}", self.repo.display()))?;
        std::fs::create_dir_all(&self.repo)
            .with_context(|| format!("recreate the server repo at {}", self.repo.display()))?;
        self.boot()
    }

    /// Whether an armed crash has fired and the server is refusing work.
    pub fn halted(&self) -> bool {
        self.faults.halted()
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

/// Claim a listening socket. Port 0 means any free port.
///
/// The listener is bound before its address is announced, and a restart asks
/// for the port of the first boot, because the agents keep that address in
/// their store configuration. The port is free between the stop and the bind,
/// so it must be one that nobody else is given: the operating system hands out
/// only ports above [`PORTS`] to `:0` listeners and outgoing connections.
pub fn bind(addr: &str) -> Result<std::net::TcpListener> {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let Some(host) = addr.strip_suffix(":0") else {
        return std::net::TcpListener::bind(addr).with_context(|| format!("bind {addr}"));
    };
    // Test processes run side by side, so each starts at another place.
    let start = std::process::id() as usize * 997;
    let mut last = None;
    for _ in 0..PORTS.len() {
        let port =
            PORTS.start + ((start + usize::from(NEXT.fetch_add(1, Relaxed))) % PORTS.len()) as u16;
        match std::net::TcpListener::bind((host, port)) {
            Ok(listener) => return Ok(listener),
            Err(err) => last = Some(err),
        }
    }
    Err(last.expect("at least one attempt")).with_context(|| format!("bind {host}: no free port"))
}

/// Below the ephemeral range of Linux (32768) and of macOS (49152).
const PORTS: std::ops::Range<u16> = 12000..32000;

impl Drop for Cluster {
    fn drop(&mut self) {
        self.stop();
    }
}
