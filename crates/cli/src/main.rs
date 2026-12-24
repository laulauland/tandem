//! tandem — jj workspaces over the network.
//!
//! Single binary:
//!   tandem serve --listen <addr> --repo <path>   → server mode
//!   tandem clone <addr> <dir> --workspace <name> → create or attach a workspace
//!   tandem daemon [dir]                          → watch, snapshot, publish
//!   tandem <jj args>                             → stock jj via CliRunner

use jj_tandem_client::{
    forge_create_repo, forge_delete_repo_with_purge, forge_github_app_disconnect,
    forge_github_app_status, forge_import_git_bundle, forge_import_github, forge_import_local_git,
    forge_list_repos, forge_whoami, LandRequest, TandemClient,
};
use jj_tandem_protocol::forge::{
    validate_github_owner, validate_github_repo, CheckRun, CheckStatus, ForgeRole, GitHubAppSource,
    GitHubAppStatusResponse, ImportGitHubRequest, MirrorSyncState, ReportCheckRequest,
    SetGitHubMirrorRequest,
};
use jj_tandem_protocol::names::RepositoryName;
use jj_tandem_server::{self as server, control, resolve_control_socket};
use jj_tandem_workspace::{
    checkout_ephemeral, clone_tandem_workspace_with_options, init_tandem_workspace, is_running,
    read_status, resolve_debounce, run_daemon, run_watch as watch_heads,
    user_settings_from_environment, CheckoutSummary, CloneOptions, DaemonOptions, WorkspaceOrigin,
};

use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

mod address;
use address::CloneTarget;

// ─── Help text ────────────────────────────────────────────────────────────────

const AFTER_HELP: &str = "\
JJ COMMANDS:
    All standard jj commands work transparently:
      td log            Show commit history
      td new            Create a new change
      td diff           Show changes in a revision
      td file show      Print file contents at a revision
      td bookmark       Manage bookmarks
      td describe       Update change description
      ... and every other jj command

ENVIRONMENT:
    TANDEM_SERVER           Server address (host:port or URL) — used by the
                            tandem backend when connecting to a remote store
    TANDEM_WORKSPACE        Workspace name for `td init` when --workspace
                            is not provided
    TANDEM_AUTH             Authentication mode for `td serve`: tailscale
                            (default) or none
    TANDEM_TAILSCALE_SOCKET Local tailscaled Unix socket for Tailscale
                            authentication. Defaults to
                            /var/run/tailscale/tailscaled.sock
    TANDEM_TAILSCALE_CAP_KEY
                            Capability key that carries forge grants in
                            Tailscale WhoIs CapMap. Defaults to
                            tandem.dev/cap/forge
    TANDEM_AS               Dev/test identity for `--auth none` servers:
                            admin, readonly, or workspace:<name>
    TANDEM_LISTEN           Listen address for `td up` (host:port).
                            If unset, tandem auto-selects a free port
                            in 0.0.0.0:13013-13063
    TANDEM_DEBOUNCE_MS      How long `td daemon` collects file changes
                            before it snapshots. It is a durability window:
                            work done inside one is work a dying machine takes
                            with it. Defaults to 1000
    TANDEM_CACHE_DIR        Where the client keeps its cache of objects,
                            operations and views. All workspaces and agents of
                            one OS user share it, and it can be baked into an
                            image. Entries are kept apart by server URL. Do not
                            use a directory that another user can write.
                            Defaults to $XDG_CACHE_HOME/tandem, else
                            $HOME/.cache/tandem
    TANDEM_CACHE_MAX_BYTES  Maximum bytes in that cache, over all servers. The
                            least recently used entries go first. Defaults to
                            5368709120 (5 GiB), 0 disables the cache
    TANDEM_DISABLE_CACHE    Set to 1/true to read everything from the server
    TANDEM_NVME_CACHE_MAX_BYTES
                            Maximum bytes that the server keeps in its local
                            caches for each repository: one half for objects that
                            it wrote, one half for segments of the bucket.
                            Defaults to 2 GiB
    TANDEM_COMPACT_INTERVAL_SECS
                            Interval in seconds for background compaction and GC
                            in `td serve` (default: 3600). Many new publishes
                            start one earlier. 0 disables both
    TANDEM_GITHUB_APP_ID    GitHub App numeric ID used to authenticate one-way
                            push mirrors in `td serve`
    TANDEM_GITHUB_APP_PRIVATE_KEY_PATH
                            Path to the GitHub App RSA private key PEM file
                            (PKCS#1 or PKCS#8); read at startup and kept in
                            memory only
    TANDEM_GITHUB_APP_INSTALLATION_ID
                            Default GitHub App installation ID when not
                            overridden per repository
    TANDEM_MIRROR_INTERVAL_SECS
                            Interval in seconds for background GitHub mirror
                            reconciliation in `td serve` (defaults to 30;
                            0 disables background mirroring)
    TANDEM_STATE_DIR        Directory where `td serve` persists runtime state
                            such as manifest-configured GitHub App credentials
                            (defaults to $STATE_DIRECTORY, else
                            <repo>/.tandem-host)

SETUP:
    # Start a multi-repository forge authenticated by Tailscale
    td serve --listen 0.0.0.0:13013 --repo /srv/forge

    # Check who you are and create a repository
    td whoami --server forge.ts.net
    td repo create --server forge.ts.net monorepo

    # Connect, inspect, or disconnect the server's GitHub App
    td github setup --server forge.ts.net --open --wait
    td github status --server forge.ts.net
    td github disconnect --server forge.ts.net

    # Import a local Git repo over HTTP (or --server-local on the host), export back to Git
    td repo import --server forge.ts.net ./existing-git project
    td repo import --server forge.ts.net github:<owner>/<repo> --mirror
    td repo export --server forge.ts.net/project ./exported-git

    # Configure, inspect, sync, and remove a one-way GitHub push mirror
    td repo mirror set --server forge.ts.net/project owner/repo --bookmark main
    td repo mirror status --server forge.ts.net/project
    td repo mirror sync --server forge.ts.net/project
    td repo mirror remove --server forge.ts.net/project

    # Clone a repository into a workspace (add --create to create it on demand)
    td clone forge.ts.net/monorepo ./work --workspace agent-a

    # Clone sparsely: materialize only the paths this workspace needs
    td clone forge.ts.net/monorepo ./api --workspace agent-api --sparse services/api

    # Ephemeral read-only checkout for CI (no .jj, no workspace writes)
    td checkout forge.ts.net/monorepo ./ci --rev main --sparse services/api

    # Search the whole revision on the server, even outside the sparse checkout
    td search 'needle' --rev main --path services/api

    # List workspaces and land a workspace change onto main
    td workspaces --server forge.ts.net
    td land workspace:agent-api --into main --server forge.ts.net/monorepo

    # Report a CI check and list checks for a revision
    td checks report --server forge.ts.net/monorepo --name unit --status passed --rev main
    td checks list --server forge.ts.net/monorepo --rev main

    # Let file changes publish themselves
    cd work
    td daemon &
    echo 'hello' > hello.txt

    # Use jj normally
    td describe -m 'add hello'
    td log";

const SERVE_AFTER_HELP: &str = "\
EXAMPLES:
    # Multi-repository forge, Tailscale capability authentication
    td serve --listen 0.0.0.0:13013 --repo /srv/forge

    # Single-repository server without authentication (local development)
    td serve --listen 127.0.0.1:13013 --repo /srv/project --single-repo --auth none

    # Point Tailscale authentication at a specific tailscaled socket
    td serve --auth tailscale --tailscale-socket /var/run/tailscale/tailscaled.sock";

const INIT_AFTER_HELP: &str = "\
EXAMPLES:
    TANDEM_SERVER=127.0.0.1:13013 td init .";

const CLONE_AFTER_HELP: &str = "\
EXAMPLES:
    td clone forge.ts.net/monorepo ./work --workspace agent-a
    td clone forge.ts.net/monorepo ./work --workspace agent-a --create
    td clone forge.ts.net/monorepo ./api --workspace agent-api --sparse services/api
    td clone 127.0.0.1:13013 ./work --workspace agent-a

A repository address names the forge repository to clone; `--create` creates
it first when it does not exist. A clone of a workspace name the server already
knows attaches to it: the files that come back are the last snapshot that name
published, wherever the machine that published them has gone. It also fills the
local cache, which is what makes it the thing to run when baking an image.
`--sparse <path>` (repeatable) materializes only the named paths; `td search`
still queries the whole revision on the server.";

const DAEMON_AFTER_HELP: &str = "\
EXAMPLES:
    td daemon
    td daemon /path/to/workspace --debounce-ms 300
    td daemon --status

The daemon watches the workspace for file changes and publishes each burst of
them as one jj operation. Nothing has to ask it to: there is no checkpoint
command, and no `jj` command has to be run for work to be durable.

A head change published anywhere else marks this workspace stale and stops
there. `td workspace update-stale` is never run for you — it moves files
under whoever is editing them, and that is a decision, not a reflex.";

const SERVER_AFTER_HELP: &str = "\
EXAMPLES:
    td server status
    td server logs --level debug
    td server logs --json";

// ─── CLI definition ───────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "td",
    version,
    about = "tandem — jj workspaces over the network",
    after_help = AFTER_HELP,
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum AuthChoice {
    Tailscale,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CheckStatusChoice {
    Queued,
    Running,
    Passed,
    Failed,
    Cancelled,
}

impl From<CheckStatusChoice> for CheckStatus {
    fn from(status: CheckStatusChoice) -> Self {
        match status {
            CheckStatusChoice::Queued => CheckStatus::Queued,
            CheckStatusChoice::Running => CheckStatus::Running,
            CheckStatusChoice::Passed => CheckStatus::Passed,
            CheckStatusChoice::Failed => CheckStatus::Failed,
            CheckStatusChoice::Cancelled => CheckStatus::Cancelled,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Start the tandem server (foreground)
    #[command(after_help = SERVE_AFTER_HELP)]
    Serve {
        /// Address to listen on (e.g. 0.0.0.0:13013)
        #[arg(long)]
        listen: String,
        /// Path to the repository directory
        #[arg(long)]
        repo: String,
        /// Log level (trace, debug, info, warn, error)
        #[arg(long, default_value = "info")]
        log_level: String,
        /// Log format (text, json)
        #[arg(long, default_value = "text")]
        log_format: String,
        /// Path to control socket
        #[arg(long)]
        control_socket: Option<String>,
        /// Run as daemon (internal, set by `td up`)
        #[arg(long, hide = true)]
        daemon: bool,
        /// Log file path (used in daemon mode)
        #[arg(long)]
        log_file: Option<String>,
        /// Bucket holding the write-ahead log: a directory path, file://…, or
        /// s3://<bucket>[/<prefix>][?endpoint=…&region=…&anonymous=true].
        /// Defaults to a directory inside the repo.
        #[arg(long, env = "TANDEM_BUCKET")]
        bucket: Option<String>,
        /// Authentication mode: Tailscale capability forge, or none for local
        /// development
        #[arg(long, env = "TANDEM_AUTH", default_value = "tailscale")]
        auth: AuthChoice,
        /// Local tailscaled Unix socket used for Tailscale WhoIs lookups
        #[arg(
            long,
            env = "TANDEM_TAILSCALE_SOCKET",
            default_value = server::tailscale::DEFAULT_TAILSCALE_SOCKET
        )]
        tailscale_socket: String,
        /// Capability key that carries forge grants in Tailscale CapMap
        #[arg(
            long,
            env = "TANDEM_TAILSCALE_CAP_KEY",
            default_value = server::tailscale::DEFAULT_CAP_KEY
        )]
        cap_key: String,
        /// Serve one repository at the root API instead of a multi-repository
        /// forge
        #[arg(long)]
        single_repo: bool,
        /// Interval in seconds for background compaction and GC; many new publishes start one earlier (0 disables both)
        #[arg(long, env = "TANDEM_COMPACT_INTERVAL_SECS", default_value_t = 3600)]
        compact_interval_secs: u64,
        /// Interval in seconds for background GitHub push mirror sync (0 disables)
        #[arg(long, env = "TANDEM_MIRROR_INTERVAL_SECS", default_value_t = 30)]
        mirror_interval_secs: u64,
        /// Directory for persistent server state (GitHub App manifest credentials, etc.)
        #[arg(long, env = "TANDEM_STATE_DIR")]
        state_dir: Option<std::path::PathBuf>,
        /// Also serve /metrics, /readyz, and /healthz on this address, WITHOUT
        /// authentication. /metrics shows repository names, so use a loopback
        /// or private address.
        #[arg(long, env = "TANDEM_OPS_LISTEN")]
        ops_listen: Option<String>,
    },

    /// Initialize a tandem-backed workspace
    #[command(after_help = INIT_AFTER_HELP)]
    Init {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Workspace name (auto-generated if omitted)
        #[arg(long, env = "TANDEM_WORKSPACE")]
        workspace: Option<String>,
        /// Workspace directory
        #[arg(default_value = ".")]
        path: String,
    },

    /// Create a tandem workspace, or attach to one the server already has
    #[command(after_help = CLONE_AFTER_HELP)]
    Clone {
        /// Server address (host:port) or repository address (<host>/<repo>)
        #[arg(env = "TANDEM_SERVER")]
        server: String,
        /// Workspace directory
        #[arg(default_value = ".")]
        dir: String,
        /// Workspace name (auto-generated if omitted)
        #[arg(long, env = "TANDEM_WORKSPACE")]
        workspace: Option<String>,
        /// Create the named repository when the server does not have it yet
        #[arg(long)]
        create: bool,
        /// Only materialize this repository path (repeatable)
        #[arg(long = "sparse")]
        sparse: Vec<String>,
    },

    /// Materialize a revision without creating a jj workspace
    Checkout {
        /// Server address (host:port) or repository address (<host>/<repo>)
        #[arg(env = "TANDEM_SERVER")]
        server: String,
        /// Directory to write the checkout into
        #[arg(default_value = ".")]
        dir: String,
        /// Revision to check out
        #[arg(long, default_value = "main")]
        rev: String,
        /// Only materialize this repository path (repeatable)
        #[arg(long = "sparse")]
        sparse: Vec<String>,
        /// Materialize conflicted paths instead of refusing
        #[arg(long)]
        allow_conflicts: bool,
        /// Print the resolved change and commit IDs and checkout counts as JSON
        #[arg(long)]
        json: bool,
    },

    /// Search a revision on the server
    Search {
        /// Text or regular expression to find
        query: String,
        /// Server address (host:port) or repository address (<host>/<repo>)
        #[arg(long, env = "TANDEM_SERVER")]
        server: Option<String>,
        /// Revision to search
        #[arg(long, default_value = "main")]
        rev: String,
        /// Restrict search to this repository path
        #[arg(long)]
        path: Option<String>,
        /// Treat the query as a regular expression
        #[arg(long)]
        regex: bool,
        /// Maximum number of matches
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// List workspaces on the server
    Workspaces {
        /// Server address (host:port) or repository address (<host>/<repo>)
        #[arg(long, env = "TANDEM_SERVER")]
        server: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Report and list CI checks
    Checks {
        #[command(subcommand)]
        command: ChecksCommands,
    },

    /// Land a workspace or revision, with every commit the bookmark lacks
    Land {
        /// Source workspace (workspace:<name>) or revision
        #[arg(value_parser = clap::builder::NonEmptyStringValueParser::new())]
        source: String,
        /// Server address (host:port) or repository address (<host>/<repo>)
        #[arg(long, env = "TANDEM_SERVER")]
        server: Option<String>,
        /// Target bookmark to land onto
        #[arg(
            long,
            default_value = "main",
            value_parser = clap::builder::NonEmptyStringValueParser::new()
        )]
        into: String,
        /// Land even if the landed tip has conflicts
        #[arg(long)]
        allow_conflicts: bool,
        /// Override the description of the landed tip
        #[arg(long)]
        message: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Show the authenticated identity and forge grants
    Whoami {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Manage the server's GitHub App connection
    Github {
        #[command(subcommand)]
        command: GithubCommands,
    },

    /// Manage forge repositories
    Repo {
        #[command(subcommand)]
        command: RepoCommands,
    },

    /// Watch a workspace and publish its file changes as operations
    #[command(after_help = DAEMON_AFTER_HELP)]
    Daemon {
        /// Workspace directory
        #[arg(default_value = ".")]
        path: String,
        /// How long a burst of file changes is collected before it is
        /// snapshotted. This is the durability window
        #[arg(long)]
        debounce_ms: Option<u64>,
        /// How long each writer-role claim lasts
        #[arg(long, default_value_t = 30)]
        writer_ttl_seconds: u64,
        /// Print what this workspace's daemon is doing, and exit
        #[arg(long)]
        status: bool,
        /// Output the status as JSON
        #[arg(long)]
        json: bool,
    },

    /// Stream head change notifications (requires server)
    Watch {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
    },

    /// Start tandem server as a background daemon
    Up {
        /// Path to the repository directory
        #[arg(long)]
        repo: String,
        /// Address to listen on (e.g. 0.0.0.0:13013). If omitted, tandem auto-selects.
        #[arg(long, env = "TANDEM_LISTEN")]
        listen: Option<String>,
        /// Log level for the daemon (trace, debug, info, warn, error)
        #[arg(long, default_value = "info")]
        log_level: String,
        /// Daemon log file path
        #[arg(long)]
        log_file: Option<String>,
        /// Path to control socket
        #[arg(long)]
        control_socket: Option<String>,
        /// Bucket holding the write-ahead log (see `td serve --bucket`)
        #[arg(long, env = "TANDEM_BUCKET")]
        bucket: Option<String>,
    },

    /// Stop the tandem daemon
    Down {
        /// Path to control socket
        #[arg(long)]
        control_socket: Option<String>,
    },

    /// Tandem daemon status/log streaming commands
    #[command(after_help = SERVER_AFTER_HELP)]
    Server {
        #[command(subcommand)]
        command: ServerCommands,
    },
}

#[derive(Subcommand)]
enum GithubCommands {
    /// Show the server's GitHub App configuration status
    Status {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Start GitHub App manifest setup on the server
    Setup {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Create the GitHub App under this organization instead of your personal account
        #[arg(long)]
        org: Option<String>,
        /// Custom GitHub App display name
        #[arg(long)]
        name: Option<String>,
        /// Best-effort open the setup URL in a browser
        #[arg(long)]
        open: bool,
        /// Poll until the GitHub App is created and installed
        #[arg(long)]
        wait: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Disconnect the server's manifest-configured GitHub App
    Disconnect {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
    },
}

#[derive(Subcommand)]
enum RepoCommands {
    /// List repositories visible to this identity
    List {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Create an empty repository
    Create {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name
        name: String,
        /// Optional repository description
        #[arg(long)]
        description: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete a repository
    Delete {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name
        name: String,
        /// Also delete all bucket objects under repos/<name>/
        #[arg(long)]
        purge: bool,
    },
    /// Import a local or GitHub Git repository as a named forge repository
    Import {
        /// Server address (host:port or URL)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Local Git repository path, or github:<owner>/<repo>[.git] / https://github.com/<owner>/<repo>[.git]
        path: String,
        /// Repository name on the forge (required for local paths; defaults to GitHub repo name)
        name: Option<String>,
        /// Git branch to import (defaults to the default branch)
        #[arg(long)]
        branch: Option<String>,
        /// Read the Git repository directly from the server's filesystem instead of uploading a bundle
        #[arg(long)]
        server_local: bool,
        /// Configure a one-way GitHub push mirror after importing from GitHub
        #[arg(long)]
        mirror: bool,
        /// Bookmark to mirror when --mirror is set (repeatable)
        #[arg(long = "bookmark", requires = "mirror")]
        bookmarks: Vec<String>,
        /// Override the GitHub App installation ID for the import and mirror
        #[arg(long)]
        installation_id: Option<u64>,
        /// Force-push mirrored branches when --mirror is set
        #[arg(long, requires = "mirror")]
        force: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Export a forge repository (or a single revision) as a Git repository or bundle
    Export {
        /// Server address (host:port or URL) or repository address (<host>/<repo>)
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name on a multi-repository forge (omit if included in --server)
        #[arg(long)]
        name: Option<String>,
        /// Destination directory for the Git repository (or output file with --bundle)
        dest: String,
        /// Export a specific revision instead of all bookmarks
        #[arg(long)]
        rev: Option<String>,
        /// Branch name to use when --rev is specified (default: main)
        #[arg(long)]
        branch: Option<String>,
        /// Write the raw .bundle file instead of unpacking a Git repository
        #[arg(long)]
        bundle: bool,
        /// Output summary as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show repository storage statistics
    Status {
        /// Server address (host:port or URL) or repository address
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name on a multi-repository forge
        name: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Compact repository storage and optionally delete stale data
    Compact {
        /// Server address (host:port or URL) or repository address
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name on a multi-repository forge
        name: Option<String>,
        /// Delete stale WAL entries, segments, and checkpoints
        #[arg(long)]
        gc: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage a one-way GitHub push mirror for a repository
    Mirror {
        #[command(subcommand)]
        command: MirrorCommands,
    },
}

#[derive(Subcommand)]
enum MirrorCommands {
    /// Show GitHub mirror configuration and sync status
    Status {
        /// Server address (host:port or URL) or repository address
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name on a multi-repository forge
        #[arg(long)]
        name: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Configure the GitHub push mirror target for a repository
    Set {
        /// Server address (host:port or URL) or repository address
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name on a multi-repository forge
        #[arg(long)]
        name: Option<String>,
        /// Target GitHub repository (<owner>/<repo>[.git] or https://github.com/<owner>/<repo>[.git])
        target: String,
        /// Bookmark to mirror (repeatable; defaults to server default)
        #[arg(long = "bookmark")]
        bookmarks: Vec<String>,
        /// Override the GitHub App installation ID for this repository
        #[arg(long)]
        installation_id: Option<u64>,
        /// Force-push mirrored branches
        #[arg(long)]
        force: bool,
        /// Save the mirror configuration in a disabled state
        #[arg(long)]
        disabled: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove the GitHub push mirror configuration
    Remove {
        /// Server address (host:port or URL) or repository address
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name on a multi-repository forge
        #[arg(long)]
        name: Option<String>,
    },
    /// Trigger an immediate GitHub mirror sync
    Sync {
        /// Server address (host:port or URL) or repository address
        #[arg(long, env = "TANDEM_SERVER")]
        server: String,
        /// Repository name on a multi-repository forge
        #[arg(long)]
        name: Option<String>,
        /// Force a push even when bookmarks match the last pushed refs
        #[arg(long)]
        force: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ChecksCommands {
    /// List CI checks for a revision, change, or commit
    List {
        /// Server address (host:port) or repository address (<host>/<repo>)
        #[arg(long, env = "TANDEM_SERVER")]
        server: Option<String>,
        /// Revision to list checks for
        #[arg(long)]
        rev: Option<String>,
        /// Change id to filter checks by
        #[arg(long)]
        change_id: Option<String>,
        /// Commit id to filter checks by
        #[arg(long)]
        commit_id: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Report or update a CI check
    Report {
        /// Check name
        #[arg(long)]
        name: String,
        /// Check status
        #[arg(long, value_enum)]
        status: CheckStatusChoice,
        /// Revision whose change and commit ids are resolved when ids are omitted
        #[arg(long)]
        rev: Option<String>,
        /// Change id the check belongs to
        #[arg(long)]
        change_id: Option<String>,
        /// Commit id the check belongs to
        #[arg(long)]
        commit_id: Option<String>,
        /// Short human-readable result summary
        #[arg(long)]
        summary: Option<String>,
        /// Link to check run details
        #[arg(long)]
        url: Option<String>,
        /// Check duration in milliseconds
        #[arg(long)]
        duration_ms: Option<u64>,
        /// Server address (host:port) or repository address (<host>/<repo>)
        #[arg(long, env = "TANDEM_SERVER")]
        server: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ServerCommands {
    /// Show tandem daemon status
    Status {
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Path to control socket
        #[arg(long)]
        control_socket: Option<String>,
    },

    /// Stream logs from a running tandem daemon
    Logs {
        /// Log level filter (trace, debug, info, warn, error)
        #[arg(long, default_value = "info")]
        level: String,
        /// Output raw JSON log lines
        #[arg(long)]
        json: bool,
        /// Path to control socket
        #[arg(long)]
        control_socket: Option<String>,
    },
}

// ─── Dispatch ─────────────────────────────────────────────────────────────────

pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();

    // Route tandem-specific commands through clap.
    // Everything else falls through to jj's CliRunner which does its own
    // argument parsing — this avoids conflicts with jj global flags like
    // --no-pager, --color, -R that appear before the subcommand.
    match args.get(1).map(|s| s.as_str()) {
        None
        | Some(
            "serve" | "init" | "clone" | "checkout" | "search" | "workspaces" | "checks" | "land"
            | "whoami" | "github" | "repo" | "daemon" | "watch" | "up" | "down" | "server"
            | "--help" | "-h" | "--version" | "-V",
        ) => {}
        _ => return run_jj(),
    }

    let cli = Cli::parse();
    match cli.command {
        None => {
            Cli::command().print_help().ok();
            println!();
            ExitCode::SUCCESS
        }
        Some(Commands::Serve {
            listen,
            repo,
            log_level,
            log_format,
            control_socket,
            daemon,
            log_file,
            bucket,
            auth,
            tailscale_socket,
            cap_key,
            single_repo,
            compact_interval_secs,
            mirror_interval_secs,
            state_dir,
            ops_listen,
        }) => run_serve(
            &listen,
            ops_listen,
            &repo,
            &log_level,
            &log_format,
            control_socket.as_deref(),
            daemon,
            log_file.as_deref(),
            bucket.as_deref(),
            auth,
            &tailscale_socket,
            &cap_key,
            single_repo,
            compact_interval_secs,
            mirror_interval_secs,
            state_dir,
        ),
        Some(Commands::Init {
            server,
            workspace,
            path,
        }) => {
            let workspace_name = resolve_init_workspace_name(workspace.as_deref());
            run_tandem_init(&server, &workspace_name, &path)
        }
        Some(Commands::Clone {
            server,
            dir,
            workspace,
            create,
            sparse,
        }) => {
            show_client_warnings();
            let workspace_name = resolve_init_workspace_name(workspace.as_deref());
            run_clone(&server, create, &workspace_name, &dir, &sparse)
        }
        Some(Commands::Checkout {
            server,
            dir,
            rev,
            sparse,
            allow_conflicts,
            json,
        }) => {
            show_client_warnings();
            run_checkout(&server, &dir, &rev, &sparse, allow_conflicts, json)
        }
        Some(Commands::Search {
            query,
            server,
            rev,
            path,
            regex,
            limit,
            json,
        }) => run_search(
            &query,
            server.as_deref(),
            &rev,
            path.as_deref(),
            regex,
            limit,
            json,
        ),
        Some(Commands::Workspaces { server, json }) => run_workspaces(server.as_deref(), json),
        Some(Commands::Checks { command }) => match command {
            ChecksCommands::List {
                server,
                rev,
                change_id,
                commit_id,
                json,
            } => run_checks_list(
                server.as_deref(),
                rev.as_deref(),
                change_id.as_deref(),
                commit_id.as_deref(),
                json,
            ),
            ChecksCommands::Report {
                name,
                status,
                rev,
                change_id,
                commit_id,
                summary,
                url,
                duration_ms,
                server,
                json,
            } => run_checks_report(
                &name,
                status,
                rev.as_deref(),
                change_id.as_deref(),
                commit_id.as_deref(),
                summary.as_deref(),
                url.as_deref(),
                duration_ms,
                server.as_deref(),
                json,
            ),
        },
        Some(Commands::Land {
            source,
            server,
            into,
            allow_conflicts,
            message,
            json,
        }) => run_land(
            &source,
            server.as_deref(),
            &into,
            allow_conflicts,
            message.as_deref(),
            json,
        ),
        Some(Commands::Whoami { server, json }) => run_whoami(&server, json),
        Some(Commands::Github { command }) => match command {
            GithubCommands::Status { server, json } => run_github_status(&server, json),
            GithubCommands::Setup {
                server,
                org,
                name,
                open,
                wait,
                json,
            } => run_github_setup(&server, org.as_deref(), name.as_deref(), open, wait, json),
            GithubCommands::Disconnect { server } => run_github_disconnect(&server),
        },
        Some(Commands::Repo { command }) => match command {
            RepoCommands::List { server, json } => run_repo_list(&server, json),
            RepoCommands::Create {
                server,
                name,
                description,
                json,
            } => run_repo_create(&server, &name, description.as_deref(), json),
            RepoCommands::Delete {
                server,
                name,
                purge,
            } => run_repo_delete(&server, &name, purge),
            RepoCommands::Import {
                server,
                path,
                name,
                branch,
                server_local,
                mirror,
                bookmarks,
                installation_id,
                force,
                json,
            } => run_repo_import(
                &server,
                &path,
                name.as_deref(),
                branch.as_deref(),
                server_local,
                mirror,
                bookmarks,
                installation_id,
                force,
                json,
            ),
            RepoCommands::Export {
                server,
                name,
                dest,
                rev,
                branch,
                bundle,
                json,
            } => run_repo_export(
                &server,
                name.as_deref(),
                &dest,
                rev.as_deref(),
                branch.as_deref(),
                bundle,
                json,
            ),
            RepoCommands::Status { server, name, json } => {
                run_repo_status(&server, name.as_deref(), json)
            }
            RepoCommands::Compact {
                server,
                name,
                gc,
                json,
            } => run_repo_compact(&server, name.as_deref(), gc, json),
            RepoCommands::Mirror { command } => match command {
                MirrorCommands::Status { server, name, json } => {
                    run_repo_mirror_status(&server, name.as_deref(), json)
                }
                MirrorCommands::Set {
                    server,
                    name,
                    target,
                    bookmarks,
                    installation_id,
                    force,
                    disabled,
                    json,
                } => run_repo_mirror_set(
                    &server,
                    name.as_deref(),
                    &target,
                    bookmarks,
                    installation_id,
                    force,
                    disabled,
                    json,
                ),
                MirrorCommands::Remove { server, name } => {
                    run_repo_mirror_remove(&server, name.as_deref())
                }
                MirrorCommands::Sync {
                    server,
                    name,
                    force,
                    json,
                } => run_repo_mirror_sync(&server, name.as_deref(), force, json),
            },
        },
        Some(Commands::Daemon {
            path,
            debounce_ms,
            writer_ttl_seconds,
            status,
            json,
        }) => {
            if status {
                run_daemon_status(&path, json)
            } else {
                run_workspace_daemon(&path, debounce_ms, writer_ttl_seconds)
            }
        }
        Some(Commands::Watch { server }) => run_watch(&server),
        Some(Commands::Up {
            repo,
            listen,
            log_level,
            log_file,
            control_socket,
            bucket,
        }) => run_up(
            &repo,
            listen.as_deref(),
            &log_level,
            log_file.as_deref(),
            control_socket.as_deref(),
            bucket.as_deref(),
        ),
        Some(Commands::Down { control_socket }) => run_down(control_socket.as_deref()),
        Some(Commands::Server { command }) => match command {
            ServerCommands::Status {
                json,
                control_socket,
            } => run_status(json, control_socket.as_deref()),
            ServerCommands::Logs {
                level,
                json,
                control_socket,
            } => run_logs(&level, json, control_socket.as_deref()),
        },
    }
}

// ─── Forge control plane ──────────────────────────────────────────────────────

fn role_name(role: ForgeRole) -> &'static str {
    match role {
        ForgeRole::ReadOnly => "readonly",
        ForgeRole::Workspace => "workspace",
        ForgeRole::Admin => "admin",
    }
}

fn run_whoami(server_addr: &str, json: bool) -> ExitCode {
    match forge_whoami(server_addr, None) {
        Ok(who) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&who).unwrap());
            } else {
                println!("identity: {}", who.identity);
                println!("node: {}", who.node_name.as_deref().unwrap_or("-"));
                println!("auth: {}", who.auth_mode);
                println!("role: {}", role_name(who.role));
                println!("workspace: {}", who.workspace.as_deref().unwrap_or("-"));
                println!("repos: {}", who.repos.join(", "));
                println!(
                    "checks: {}",
                    if who.can_write_checks {
                        "read-write"
                    } else {
                        "read-only"
                    }
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_repo_list(server_addr: &str, json: bool) -> ExitCode {
    match forge_list_repos(server_addr, None) {
        Ok(listed) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&listed).unwrap());
            } else if listed.repos.is_empty() {
                println!("no repositories");
            } else {
                for repo in &listed.repos {
                    match repo.description.as_deref() {
                        Some(description) if !description.is_empty() => {
                            println!("{}\t{}", repo.name, description)
                        }
                        _ => println!("{}", repo.name),
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_repo_create(
    server_addr: &str,
    name: &str,
    description: Option<&str>,
    json: bool,
) -> ExitCode {
    match forge_create_repo(server_addr, name, description, None) {
        Ok(summary) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            } else {
                println!("created repository {}", summary.name);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_repo_delete(server_addr: &str, name: &str, purge: bool) -> ExitCode {
    match forge_delete_repo_with_purge(server_addr, name, purge, None) {
        Ok(()) => {
            if purge {
                println!("deleted and purged repository {name}");
            } else {
                println!("deleted repository {name}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn github_app_source_name(source: GitHubAppSource) -> &'static str {
    match source {
        GitHubAppSource::None => "none",
        GitHubAppSource::Env => "env",
        GitHubAppSource::Manifest => "manifest",
    }
}

fn print_github_app_status(status: &GitHubAppStatusResponse) {
    println!("configured: {}", status.configured);
    println!("source: {}", github_app_source_name(status.source));
    if let Some(app_id) = status.app_id {
        println!("app_id: {app_id}");
    }
    if let Some(slug) = status.slug.as_deref() {
        println!("slug: {slug}");
    }
    if let Some(name) = status.name.as_deref() {
        println!("name: {name}");
    }
    if let Some(html_url) = status.html_url.as_deref() {
        println!("html_url: {html_url}");
    }
    if let Some(install_url) = status.install_url.as_deref() {
        println!("install_url: {install_url}");
    }
    if let Some(installation_id) = status.default_installation_id {
        println!("default_installation_id: {installation_id}");
    }
    if let Some(setup_url) = status.setup_url.as_deref() {
        println!("setup_url: {setup_url}");
    }
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn encode_query_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(char::from(HEX_UPPER[(byte >> 4) as usize]));
            out.push(char::from(HEX_UPPER[(byte & 0x0f) as usize]));
        }
    }
    out
}

fn build_github_setup_url(base_setup_url: &str, org: Option<&str>, name: Option<&str>) -> String {
    let mut url = base_setup_url.to_string();
    let mut params = Vec::new();
    if let Some(org) = org {
        params.push(format!("org={}", encode_query_component(org)));
    }
    if let Some(name) = name {
        params.push(format!("name={}", encode_query_component(name)));
    }
    if !params.is_empty() {
        let sep = if url.contains('?') { '&' } else { '?' };
        url.push(sep);
        url.push_str(&params.join("&"));
    }
    url
}

fn open_url_best_effort(url: &str) {
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(not(target_os = "macos"))]
    let opener = "xdg-open";

    if let Err(error) = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        eprintln!("note: could not open browser with {opener}: {error}");
    }
}

fn run_github_status(server_addr: &str, json: bool) -> ExitCode {
    match forge_github_app_status(server_addr, None) {
        Ok(status) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&status).unwrap());
            } else {
                print_github_app_status(&status);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_github_setup(
    server_addr: &str,
    org: Option<&str>,
    name: Option<&str>,
    open: bool,
    wait: bool,
    json: bool,
) -> ExitCode {
    if let Some(org_name) = org {
        if let Err(error) = validate_github_owner(org_name) {
            eprintln!("error: invalid --org: {error}");
            return ExitCode::FAILURE;
        }
    }

    let status = match forge_github_app_status(server_addr, None) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    if status.source == GitHubAppSource::Env {
        eprintln!(
            "error: GitHub App at {server_addr} is configured via TANDEM_GITHUB_APP_* environment variables; unset them to use manifest setup"
        );
        return ExitCode::FAILURE;
    }

    let base_setup_url = match status.setup_url.as_deref() {
        Some(url) => url.to_string(),
        None => match CloneTarget::parse(server_addr) {
            Ok(target) => format!("{}/api/github/setup", target.forge_url),
            Err(error) => {
                eprintln!("error: {error}");
                return ExitCode::FAILURE;
            }
        },
    };
    let setup_url = build_github_setup_url(&base_setup_url, org, name);

    if json && !wait {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "setupUrl": setup_url,
                "status": status,
            }))
            .unwrap()
        );
    } else if json {
        eprintln!("setup url: {setup_url}");
    } else {
        println!("setup url: {setup_url}");
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }

    if open {
        open_url_best_effort(&setup_url);
    }

    if wait {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let connected = loop {
            match forge_github_app_status(server_addr, None) {
                Ok(current) if current.configured && current.default_installation_id.is_some() => {
                    break current;
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!("error: {error:#}");
                    return ExitCode::FAILURE;
                }
            }
            if std::time::Instant::now() >= deadline {
                eprintln!(
                    "error: timed out waiting for GitHub App setup and installation on {server_addr}"
                );
                return ExitCode::FAILURE;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        };
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "setupUrl": setup_url,
                    "status": connected,
                }))
                .unwrap()
            );
        } else {
            println!("connected GitHub App");
            print_github_app_status(&connected);
        }
    }

    ExitCode::SUCCESS
}

fn run_github_disconnect(server_addr: &str) -> ExitCode {
    match forge_github_app_disconnect(server_addr, None) {
        Ok(()) => {
            println!("disconnected GitHub App");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn is_local_git_repository(path: &Path) -> bool {
    path.exists()
        && (path.join(".git").exists()
            || (path.join("HEAD").is_file() && path.join("objects").is_dir()))
}

fn parse_github_import_source(raw: &str) -> Result<Option<(String, String)>, String> {
    let raw = raw.trim();
    if raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("github:"))
    {
        let rest = &raw[7..];
        if rest.contains("://") || rest.contains('?') || rest.contains('#') {
            return Err(format!(
                "invalid GitHub import source {raw:?}: expected github:<owner>/<repo>[.git]"
            ));
        }
        return parse_github_mirror_target(rest)
            .map(Some)
            .map_err(|error| format!("invalid GitHub import source {raw:?}: {error}"));
    }
    if let Some((scheme, rest)) = raw.split_once("://") {
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            if host.eq_ignore_ascii_case("github.com") {
                return parse_github_mirror_target(raw)
                    .map(Some)
                    .map_err(|error| format!("invalid GitHub import source {raw:?}: {error}"));
            }
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn run_repo_import(
    server_addr: &str,
    path: &str,
    name: Option<&str>,
    branch: Option<&str>,
    server_local: bool,
    mirror: bool,
    bookmarks: Vec<String>,
    installation_id: Option<u64>,
    force: bool,
    json: bool,
) -> ExitCode {
    let github_source = match parse_github_import_source(path) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };

    if let Some((owner, repo)) = github_source {
        if server_local {
            eprintln!("error: --server-local cannot be used with a GitHub import source");
            return ExitCode::FAILURE;
        }
        let repo_name_raw = name
            .map(str::to_string)
            .unwrap_or_else(|| repo.to_ascii_lowercase());
        let repo_name = match RepositoryName::parse(&repo_name_raw) {
            Ok(repo_name) => repo_name,
            Err(error) => {
                eprintln!("error: invalid repository name {repo_name_raw:?}: {error}");
                return ExitCode::FAILURE;
            }
        };
        let req = ImportGitHubRequest {
            owner,
            repo,
            branch: branch.map(str::to_string),
            installation_id,
            mirror,
            bookmarks: if bookmarks.is_empty() {
                None
            } else {
                Some(bookmarks)
            },
            force,
        };
        return match forge_import_github(server_addr, repo_name.as_str(), &req, None) {
            Ok(imported) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&imported).unwrap());
                } else {
                    println!("imported repository {}", imported.repo.name);
                    if !imported.imported_bookmarks.is_empty() {
                        println!("bookmarks: {}", imported.imported_bookmarks.join(", "));
                    }
                    if let Some(head) = imported.head_commit_id.as_deref() {
                        println!("head: {head}");
                    }
                    if let Some(mirror_cfg) = imported.mirror.as_ref() {
                        println!(
                            "mirror: {}/{} (bookmarks: {})",
                            mirror_cfg.owner,
                            mirror_cfg.repo,
                            mirror_cfg.bookmarks.join(", ")
                        );
                    }
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("error: {error:#}");
                ExitCode::FAILURE
            }
        };
    }

    let Some(name) = name else {
        eprintln!(
            "error: repository name is required when importing a local Git repository (usage: td repo import --server <addr> <path> <name>)"
        );
        return ExitCode::FAILURE;
    };
    if mirror {
        eprintln!(
            "error: --mirror is only supported when importing from GitHub; for local imports run `td repo mirror set` after importing"
        );
        return ExitCode::FAILURE;
    }

    let result = if server_local {
        forge_import_local_git(server_addr, name, path, branch, None)
    } else {
        let local_path = Path::new(path);
        if !is_local_git_repository(local_path) {
            eprintln!(
                "error: local path {path:?} is not a Git repository; pass --server-local if it lives on the server"
            );
            return ExitCode::FAILURE;
        }
        let temp = match tempfile::TempDir::new() {
            Ok(temp) => temp,
            Err(error) => {
                eprintln!("error: create temporary directory for Git bundle: {error}");
                return ExitCode::FAILURE;
            }
        };
        let bundle_path = temp.path().join("import.bundle");
        let output = match std::process::Command::new("git")
            .arg("-C")
            .arg(local_path)
            .args(["bundle", "create"])
            .arg(&bundle_path)
            .arg("--branches")
            .output()
        {
            Ok(output) => output,
            Err(error) => {
                eprintln!("error: failed to run git bundle create on {path:?}: {error}");
                return ExitCode::FAILURE;
            }
        };
        if !output.status.success() {
            eprintln!(
                "error: git bundle create failed for {path:?}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return ExitCode::FAILURE;
        }
        let bundle_bytes = match std::fs::read(&bundle_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!(
                    "error: read temporary Git bundle {}: {error}",
                    bundle_path.display()
                );
                return ExitCode::FAILURE;
            }
        };
        forge_import_git_bundle(server_addr, name, bundle_bytes, branch, None)
    };
    match result {
        Ok(imported) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&imported).unwrap());
            } else {
                println!("imported repository {}", imported.repo.name);
                if !imported.imported_bookmarks.is_empty() {
                    println!("bookmarks: {}", imported.imported_bookmarks.join(", "));
                }
                if let Some(head) = imported.head_commit_id.as_deref() {
                    println!("head: {head}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_repo_export(
    server_addr: &str,
    name: Option<&str>,
    dest: &str,
    rev: Option<&str>,
    branch: Option<&str>,
    bundle: bool,
    json: bool,
) -> ExitCode {
    let base_url = match resolve_storage_base_url(server_addr, name) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let bundle_bytes = match client.forge_export_git_bundle(rev, branch) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let dest_path = Path::new(dest);
    if bundle {
        if let Some(parent) = dest_path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    eprintln!(
                        "error: create parent directory {}: {error}",
                        parent.display()
                    );
                    return ExitCode::FAILURE;
                }
            }
        }
        if let Err(error) = std::fs::write(dest_path, &bundle_bytes) {
            eprintln!("error: write Git bundle {}: {error}", dest_path.display());
            return ExitCode::FAILURE;
        }
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dest": dest,
                    "bundle": true,
                    "bytes": bundle_bytes.len(),
                }))
                .unwrap()
            );
        } else {
            println!(
                "exported Git bundle to {dest} ({} bytes)",
                bundle_bytes.len()
            );
        }
        return ExitCode::SUCCESS;
    }

    if dest_path.exists() {
        if !dest_path.is_dir() {
            eprintln!("error: export destination {dest:?} already exists and is not a directory");
            return ExitCode::FAILURE;
        }
        match std::fs::read_dir(dest_path) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    eprintln!("error: export destination directory {dest:?} is not empty");
                    return ExitCode::FAILURE;
                }
            }
            Err(error) => {
                eprintln!("error: inspect export destination {dest:?}: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Err(error) = std::fs::create_dir_all(dest_path) {
        eprintln!(
            "error: create export destination {}: {error}",
            dest_path.display()
        );
        return ExitCode::FAILURE;
    }
    let temp = match tempfile::TempDir::new() {
        Ok(temp) => temp,
        Err(error) => {
            eprintln!("error: create temporary directory for Git export: {error}");
            return ExitCode::FAILURE;
        }
    };
    let bundle_path = temp.path().join("export.bundle");
    if let Err(error) = std::fs::write(&bundle_path, &bundle_bytes) {
        eprintln!(
            "error: write temporary Git bundle {}: {error}",
            bundle_path.display()
        );
        return ExitCode::FAILURE;
    }
    let run_git = |args: &[&str]| -> Result<String, String> {
        let output = std::process::Command::new("git")
            .args(args)
            .output()
            .map_err(|error| format!("failed to run git {args:?}: {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!("git {args:?} failed: {stderr}"));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let dest_str = dest_path.to_string_lossy();
    let bundle_str = bundle_path.to_string_lossy();
    if let Err(message) =
        run_git(&["init", "--quiet", "-b", "main", "--", &dest_str]).and_then(|_| {
            run_git(&[
                "-C",
                &dest_str,
                "fetch",
                "--quiet",
                "--update-head-ok",
                &bundle_str,
                "+refs/heads/*:refs/heads/*",
            ])
        })
    {
        eprintln!("error: {message}");
        return ExitCode::FAILURE;
    }
    let branches: Vec<String> = match run_git(&[
        "-C",
        &dest_str,
        "for-each-ref",
        "--format=%(refname:short)",
        "refs/heads",
    ]) {
        Ok(output) => output
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::FAILURE;
        }
    };
    let checked_out = branch
        .filter(|requested| branches.iter().any(|name| name == requested))
        .or_else(|| {
            branches
                .iter()
                .find(|name| name.as_str() == "main")
                .map(String::as_str)
        })
        .or_else(|| {
            branches
                .iter()
                .find(|name| name.as_str() == "master")
                .map(String::as_str)
        })
        .or_else(|| branches.first().map(String::as_str))
        .map(str::to_string);
    if let Some(selected) = checked_out.as_deref() {
        if let Err(message) = run_git(&["-C", &dest_str, "checkout", "--quiet", selected]) {
            eprintln!("error: {message}");
            return ExitCode::FAILURE;
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "dest": dest,
                "bundle": false,
                "bytes": bundle_bytes.len(),
                "branches": branches,
                "checkedOut": checked_out,
            }))
            .unwrap()
        );
    } else {
        println!("exported Git repository to {dest}");
        if !branches.is_empty() {
            println!("branches: {}", branches.join(", "));
        }
        if let Some(selected) = checked_out.as_deref() {
            println!("checked out: {selected}");
        }
    }
    ExitCode::SUCCESS
}

fn resolve_storage_base_url(server: &str, name: Option<&str>) -> Result<String, String> {
    let target = CloneTarget::parse(server)?;
    match name {
        Some(repo_name) => {
            let repo_name = RepositoryName::parse(repo_name)
                .map_err(|error| format!("invalid repository name {repo_name:?}: {error}"))?;
            Ok(format!("{}/repos/{}", target.forge_url, repo_name.as_str()))
        }
        None => Ok(target.base_url),
    }
}

fn run_repo_status(server_addr: &str, name: Option<&str>, json: bool) -> ExitCode {
    let base_url = match resolve_storage_base_url(server_addr, name) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match client.forge_storage_stats() {
        Ok(stats) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&stats).unwrap());
            } else {
                println!("backend: {}", stats.backend);
                println!("location: {}", stats.location);
                println!(
                    "checkpoint: {} ({})",
                    if stats.checkpoint_loaded {
                        "loaded"
                    } else {
                        "not loaded"
                    },
                    stats.checkpoint_id.as_deref().unwrap_or("-")
                );
                println!("segments: {}", stats.segment_count);
                println!("indexed objects: {}", stats.indexed_objects);
                println!("replayed entries: {}", stats.replayed_entries);
                println!(
                    "nvme cache: {}/{} bytes ({} entries)",
                    stats.nvme_cache_used_bytes,
                    stats.nvme_cache_max_bytes,
                    stats.nvme_cache_entries
                );
                println!(
                    "nvme hits/misses/evictions: {}/{}/{}",
                    stats.nvme_cache_hits, stats.nvme_cache_misses, stats.nvme_cache_evictions
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_repo_compact(server_addr: &str, name: Option<&str>, gc: bool, json: bool) -> ExitCode {
    let base_url = match resolve_storage_base_url(server_addr, name) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match client.forge_compact(gc) {
        Ok(compact) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&compact).unwrap());
            } else {
                println!("checkpointId: {}", compact.checkpoint_id);
                println!("newSegmentIds: {}", compact.new_segment_ids.join(" "));
                println!(
                    "packed: {} objects, {} -> {} bytes",
                    compact.packed_objects,
                    compact.packed_raw_bytes,
                    compact.packed_compressed_bytes
                );
                println!("live segments: {}", compact.live_segments);
                println!(
                    "swept: {} wal entries, {} segments, {} checkpoints",
                    compact.swept_wal_entries, compact.swept_segments, compact.swept_checkpoints
                );
            }
            if let Some(error) = &compact.sweep_error {
                eprintln!("warning: the checkpoint is in place, but garbage stays: {error}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn parse_github_mirror_target(raw: &str) -> Result<(String, String), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(
            "empty GitHub mirror target: expected <owner>/<repo>[.git] or https://github.com/<owner>/<repo>[.git]"
                .to_string(),
        );
    }

    let path = match raw.split_once("://") {
        Some((scheme, rest)) => {
            if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
                return Err(format!(
                    "invalid GitHub mirror target {raw:?}: unsupported scheme {scheme:?} (expected https://github.com/<owner>/<repo>[.git])"
                ));
            }
            if rest.contains('?') || rest.contains('#') {
                return Err(format!(
                    "invalid GitHub mirror target {raw:?}: queries and fragments are not allowed"
                ));
            }
            let Some((host, path)) = rest.split_once('/') else {
                return Err(format!(
                    "invalid GitHub mirror target {raw:?}: expected <owner>/<repo>[.git] after host"
                ));
            };
            if !host.eq_ignore_ascii_case("github.com") {
                return Err(format!(
                    "invalid GitHub mirror target {raw:?}: unsupported host {host:?} (expected github.com)"
                ));
            }
            path
        }
        None => {
            if raw.contains('?') || raw.contains('#') {
                return Err(format!(
                    "invalid GitHub mirror target {raw:?}: queries and fragments are not allowed"
                ));
            }
            raw
        }
    };

    let segments: Vec<&str> = path.split('/').collect();
    let [owner, repo_raw] = segments.as_slice() else {
        return Err(format!(
            "invalid GitHub mirror target {raw:?}: expected <owner>/<repo>[.git]"
        ));
    };
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
    validate_github_owner(owner)?;
    validate_github_repo(repo)?;
    Ok(((*owner).to_string(), repo.to_string()))
}

fn mirror_state_name(state: MirrorSyncState) -> &'static str {
    match state {
        MirrorSyncState::Idle => "idle",
        MirrorSyncState::Synced => "synced",
        MirrorSyncState::Error => "error",
    }
}

fn format_pushed_refs(pushed_refs: &std::collections::BTreeMap<String, String>) -> String {
    if pushed_refs.is_empty() {
        "-".to_string()
    } else {
        pushed_refs
            .iter()
            .map(|(branch, commit)| format!("{branch}={commit}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn run_repo_mirror_status(server_addr: &str, name: Option<&str>, json: bool) -> ExitCode {
    let base_url = match resolve_storage_base_url(server_addr, name) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match client.forge_get_github_mirror() {
        Ok(response) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&response).unwrap());
            } else {
                println!(
                    "app: {}",
                    if response.app_configured {
                        "configured"
                    } else {
                        "unconfigured"
                    }
                );
                if let Some(config) = response.config.as_ref() {
                    println!("target: {}/{}", config.owner, config.repo);
                    println!("enabled: {}", config.enabled);
                    println!("bookmarks: {}", config.bookmarks.join(", "));
                    println!("force: {}", config.force);
                    if let Some(installation_id) = config.installation_id {
                        println!("installation_id: {installation_id}");
                    }
                } else {
                    println!("mirror: none");
                }
                if let Some(status) = response.status.as_ref() {
                    println!("state: {}", mirror_state_name(status.state));
                    println!(
                        "last_attempt_at: {}",
                        status
                            .last_attempt_at
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "-".to_string())
                    );
                    println!(
                        "last_success_at: {}",
                        status
                            .last_success_at
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "-".to_string())
                    );
                    if let Some(last_error) = status.last_error.as_deref() {
                        println!("last_error: {last_error}");
                    }
                    println!("pushed_refs: {}", format_pushed_refs(&status.pushed_refs));
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_repo_mirror_set(
    server_addr: &str,
    name: Option<&str>,
    target: &str,
    bookmarks: Vec<String>,
    installation_id: Option<u64>,
    force: bool,
    disabled: bool,
    json: bool,
) -> ExitCode {
    let (owner, repo) = match parse_github_mirror_target(target) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let base_url = match resolve_storage_base_url(server_addr, name) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let request = SetGitHubMirrorRequest {
        owner,
        repo,
        installation_id,
        bookmarks: if bookmarks.is_empty() {
            None
        } else {
            Some(bookmarks)
        },
        force,
        enabled: Some(!disabled),
    };
    match client.forge_set_github_mirror(&request) {
        Ok(response) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&response).unwrap());
            } else {
                if let Some(config) = response.config.as_ref() {
                    println!("target: {}/{}", config.owner, config.repo);
                    println!("bookmarks: {}", config.bookmarks.join(", "));
                    println!("enabled: {}", config.enabled);
                    println!("force: {}", config.force);
                }
                println!(
                    "app: {}",
                    if response.app_configured {
                        "configured"
                    } else {
                        "unconfigured"
                    }
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_repo_mirror_remove(server_addr: &str, name: Option<&str>) -> ExitCode {
    let base_url = match resolve_storage_base_url(server_addr, name) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match client.forge_delete_github_mirror() {
        Ok(()) => {
            println!("removed GitHub mirror");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_repo_mirror_sync(
    server_addr: &str,
    name: Option<&str>,
    force: bool,
    json: bool,
) -> ExitCode {
    let base_url = match resolve_storage_base_url(server_addr, name) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match client.forge_sync_github_mirror(force) {
        Ok(response) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&response).unwrap());
            } else if response.skipped {
                println!(
                    "skipped (state: {})",
                    mirror_state_name(response.status.state)
                );
            } else {
                println!("state: {}", mirror_state_name(response.status.state));
                println!("pushed_refs: {}", format_pushed_refs(&response.pushed_refs));
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

// ─── Watch mode ───────────────────────────────────────────────────────────────

fn run_watch(server_addr: &str) -> ExitCode {
    if let Err(err) = watch_heads(server_addr) {
        eprintln!("error: {err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

// ─── Server mode ──────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn run_serve(
    listen_addr: &str,
    ops_listen_addr: Option<String>,
    repo_path: &str,
    log_level: &str,
    log_format: &str,
    control_socket: Option<&str>,
    daemon: bool,
    log_file: Option<&str>,
    bucket: Option<&str>,
    auth: AuthChoice,
    tailscale_socket: &str,
    cap_key: &str,
    single_repo: bool,
    compact_interval_secs: u64,
    mirror_interval_secs: u64,
    state_dir: Option<std::path::PathBuf>,
) -> ExitCode {
    // In daemon mode, stdout/stderr are already redirected to the log file
    // by `run_up` before spawning this process. Nothing extra needed here.

    // A multi-threaded runtime, because the HTTP handlers hand their work to
    // blocking threads: a jj-lib read or a bucket write must not sit on the
    // reactor while another request waits behind it.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(server::BLOCKING_THREADS)
        .build()
        .unwrap();

    let auth_config = match auth {
        AuthChoice::Tailscale => server::AuthConfig::Tailscale {
            socket_path: Path::new(tailscale_socket).to_path_buf(),
            cap_key: cap_key.to_string(),
        },
        AuthChoice::None => server::AuthConfig::None,
    };
    let opts = server::ServeOptions {
        listen_addr: listen_addr.to_string(),
        ops_listen_addr,
        repo_path: repo_path.to_string(),
        log_level: log_level.to_string(),
        log_format: log_format.to_string(),
        control_socket: control_socket.map(|s| s.to_string()),
        daemon,
        log_file: log_file.map(|s| s.to_string()),
        bucket: bucket.map(|s| s.to_string()),
        auth: auth_config,
        single_repo,
        compact_interval_secs,
        mirror_interval_secs,
        state_dir,
    };

    let stopped = match rt.block_on(server::run_serve(opts)) {
        Ok(stopped) => stopped,
        Err(err) => {
            eprintln!("error: {err:#}");
            // A bucket call that hangs must not keep the process.
            rt.shutdown_background();
            return ExitCode::FAILURE;
        }
    };
    drop(rt);
    stopped.note_clean_stop();

    ExitCode::SUCCESS
}

// ─── Up / Down / Status / Logs ────────────────────────────────────────────────

fn run_up(
    repo: &str,
    listen: Option<&str>,
    log_level: &str,
    log_file: Option<&str>,
    control_socket: Option<&str>,
    bucket: Option<&str>,
) -> ExitCode {
    match server::start_background(repo, listen, log_level, log_file, control_socket, bucket) {
        Ok(started) => {
            println!(
                "tandem running on {}, PID {}",
                started.listen_addr, started.pid
            );
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run_down(control_socket: Option<&str>) -> ExitCode {
    match server::stop_background(control_socket) {
        Ok(()) => {
            println!("tandem stopped");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run_status(json: bool, control_socket: Option<&str>) -> ExitCode {
    let sock_path = resolve_control_socket(control_socket);

    match control::client_status(&sock_path) {
        Ok(status) if status.running => {
            if json {
                println!("{}", serde_json::to_string_pretty(&status).unwrap());
            } else {
                println!("tandem is running");
                println!("  PID:      {}", status.pid);
                println!("  Role:     {}", status.role);
                let uptime = status.uptime_secs;
                if uptime >= 3600 {
                    println!("  Uptime:   {}h {}m", uptime / 3600, (uptime % 3600) / 60);
                } else if uptime >= 60 {
                    println!("  Uptime:   {}m {}s", uptime / 60, uptime % 60);
                } else {
                    println!("  Uptime:   {}s", uptime);
                }
                println!("  Repo:     {}", status.repo);
                println!("  Listen:   {}", status.listen);
                println!("  Version:  {}", status.version);
                if let Some(bucket) = status.bucket.as_ref() {
                    println!("  Bucket:   {} ({})", bucket.location, bucket.backend);
                    if bucket.materialized || bucket.replayed_entries > 0 {
                        let verb = if bucket.materialized {
                            "Materialized"
                        } else {
                            "Recovered"
                        };
                        println!(
                            "  {verb} from the bucket: {} op heads, {} WAL entries in {}ms",
                            bucket.replayed_heads, bucket.replayed_entries, bucket.replay_ms
                        );
                    }
                }
            }
            ExitCode::SUCCESS
        }
        _ => {
            if json {
                println!("{{\"running\":false}}");
            } else {
                eprintln!("tandem is not running");
            }
            ExitCode::FAILURE
        }
    }
}

fn run_logs(level: &str, json: bool, control_socket: Option<&str>) -> ExitCode {
    let sock_path = resolve_control_socket(control_socket);

    if control::client_status(&sock_path).is_err() {
        eprintln!("no tandem daemon running. Start one with `td up`.");
        return ExitCode::FAILURE;
    }

    if let Err(e) = control::client_logs(&sock_path, level, json) {
        // Connection closed = server shut down, not an error
        let msg = format!("{e}");
        if msg.contains("broken pipe")
            || msg.contains("connection reset")
            || msg.contains("end of file")
            || msg.contains("Connection reset")
        {
            return ExitCode::SUCCESS;
        }
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

// ─── Tandem init ──────────────────────────────────────────────────────────────

static WORKSPACE_NAME_COUNTER: AtomicU64 = AtomicU64::new(0);

fn resolve_init_workspace_name(explicit_or_env: Option<&str>) -> String {
    match explicit_or_env {
        Some(name) if !name.trim().is_empty() => name.to_string(),
        _ => generate_workspace_name(),
    }
}

fn generate_workspace_name() -> String {
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let counter = WORKSPACE_NAME_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("ws-{pid:x}-{now_ns:x}-{counter:x}")
}

fn load_user_settings_from_environment() -> Result<jj_lib::settings::UserSettings, String> {
    user_settings_from_environment().map_err(|e| format!("{e:#}"))
}

fn run_tandem_init(server_addr: &str, workspace_name: &str, workspace_path_str: &str) -> ExitCode {
    let settings = match load_user_settings_from_environment() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    match init_tandem_workspace(
        &settings,
        server_addr,
        workspace_name,
        Path::new(workspace_path_str),
    ) {
        Ok(workspace_path) => {
            eprintln!(
                "Initialized tandem workspace '{}' at {} (server: {})",
                workspace_name,
                workspace_path.display(),
                server_addr
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            // The whole chain, not just the top context. Every step of
            // `workspace_init` used to print its own message and the cause
            // under it — `error: workspace init failed: <step>: <cause>` — and
            // the steps are `context` calls now, so `{e:#}` is what puts that
            // line back together. It is not character-for-character the old
            // text: where a cause has causes of its own, this prints those too,
            // and the old code stopped at the first.
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

// ─── Repository target resolution ─────────────────────────────────────────────

/// Resolve the repository API base URL from an explicit `--server`/positional
/// address, or from the tandem workspace containing the current directory.
fn resolve_repo_base_url(explicit_server: Option<&str>) -> Result<String, String> {
    let cwd = std::env::current_dir()
        .map_err(|error| format!("cannot resolve current directory: {error}"))?;
    resolve_repo_base_url_from(explicit_server, &cwd)
}

fn resolve_repo_base_url_from(
    explicit_server: Option<&str>,
    start_dir: &Path,
) -> Result<String, String> {
    if let Some(server) = explicit_server {
        return CloneTarget::parse(server).map(|target| target.base_url);
    }

    let mut dir = Some(start_dir);
    while let Some(current) = dir {
        let jj_dir = current.join(".jj");
        if jj_dir.is_dir() {
            let store_dir = jj_dir.join("repo").join("store");
            let address = jj_tandem_client::repo_link::read_server_address(&store_dir)
                .map_err(|error| format!("{error}: pass --server <addr> or set TANDEM_SERVER"))?;
            return CloneTarget::parse(&address).map(|target| target.base_url);
        }
        dir = current.parent();
    }

    Err(format!(
        "no tandem server address found from {}: pass --server <addr> or set TANDEM_SERVER",
        start_dir.display()
    ))
}

/// `clone` and `checkout` do not go through jj's `CliRunner`, which would
/// install a subscriber. Without one, a degraded transfer looks like a slow
/// one. stdout stays clean for `--json`.
fn show_client_warnings() {
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_writer(std::io::stderr)
        .without_time()
        .init();
}

// ─── Clone ────────────────────────────────────────────────────────────────────

fn run_clone(
    server_addr: &str,
    create: bool,
    workspace_name: &str,
    workspace_path_str: &str,
    sparse: &[String],
) -> ExitCode {
    let target = match CloneTarget::parse(server_addr) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    // A bad path must fail before --create can change the forge.
    if let Err(error) = jj_tandem_workspace::parse_sparse_paths(sparse) {
        eprintln!("error: {error:#}");
        return ExitCode::FAILURE;
    }
    if let Some(repo_name) = target.repo.as_ref() {
        let client = match jj_tandem_client::http_client::build_http_client(Some(
            std::time::Duration::from_secs(30),
        )) {
            Ok(client) => client,
            Err(error) => {
                eprintln!("error: cannot build HTTP client: {error:#}");
                return ExitCode::FAILURE;
            }
        };
        let mut request = client.get(format!("{}/api/info", target.base_url));
        if let Some(identity) = jj_tandem_client::env::as_identity() {
            request = request.header("X-Tandem-As", identity);
        }
        let info = request.send();
        match info {
            Ok(response) if response.status().is_success() => {}
            Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
                if create {
                    if let Err(error) =
                        forge_create_repo(&target.forge_url, repo_name.as_str(), None, None)
                    {
                        eprintln!("error: {error:#}");
                        return ExitCode::FAILURE;
                    }
                } else {
                    eprintln!(
                        "error: repository `{repo_name}` was not found at {}; create it with \
                         `td repo create --server {} {repo_name}` or pass --create",
                        target.forge_url, target.forge_url
                    );
                    return ExitCode::FAILURE;
                }
            }
            Ok(response) => {
                eprintln!(
                    "error: {} answered HTTP {}",
                    target.base_url,
                    response.status()
                );
                return ExitCode::FAILURE;
            }
            Err(error) => {
                eprintln!("error: cannot reach {}: {error}", target.base_url);
                return ExitCode::FAILURE;
            }
        }
    }
    let settings = match load_user_settings_from_environment() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    match clone_tandem_workspace_with_options(
        &settings,
        &target.base_url,
        workspace_name,
        Path::new(workspace_path_str),
        CloneOptions {
            sparse_paths: sparse.to_vec(),
        },
    ) {
        Ok((workspace_path, origin)) => {
            eprintln!(
                "{} tandem workspace '{}' at {} (server: {})",
                match origin {
                    WorkspaceOrigin::Created => "Created",
                    WorkspaceOrigin::Attached => "Attached to",
                },
                workspace_name,
                workspace_path.display(),
                server_addr
            );
            println!("workspace={workspace_name} origin={}", origin.as_str());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

// ─── Ephemeral checkout / server queries ─────────────────────────────────────

fn run_checkout(
    server: &str,
    dir: &str,
    rev: &str,
    sparse: &[String],
    allow_conflicts: bool,
    json: bool,
) -> ExitCode {
    let base_url = match resolve_repo_base_url(Some(server)) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    match checkout_ephemeral(&base_url, Path::new(dir), rev, sparse, allow_conflicts) {
        Ok(summary) => {
            println!("{}", format_checkout(&summary, dir, json));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn format_checkout(summary: &CheckoutSummary, dir: &str, json: bool) -> String {
    if json {
        serde_json::to_string_pretty(summary).unwrap()
    } else {
        format!(
            "Checked out {} into {} ({} files, {} symlinks, {} objects fetched)",
            summary.commit_id,
            dir,
            summary.files_written,
            summary.symlinks_written,
            summary.objects_fetched
        )
    }
}

fn run_search(
    query: &str,
    server: Option<&str>,
    rev: &str,
    path: Option<&str>,
    regex: bool,
    limit: usize,
    json: bool,
) -> ExitCode {
    let base_url = match resolve_repo_base_url(server) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match client.forge_search(rev, query, path, regex, limit) {
        Ok(response) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&response).unwrap());
            } else {
                for item in &response.matches {
                    println!("{}:{}:{}", item.path, item.line_number, item.line);
                }
                if response.truncated {
                    eprintln!(
                        "note: results truncated at {limit} matches; increase --limit for more"
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn short_id(id: &str) -> &str {
    id.get(..id.len().min(12)).unwrap_or(id)
}

fn run_workspaces(server: Option<&str>, json: bool) -> ExitCode {
    let base_url = match resolve_repo_base_url(server) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match client.forge_workspaces() {
        Ok(listed) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&listed).unwrap());
            } else if listed.workspaces.is_empty() {
                println!("no workspaces");
            } else {
                for workspace in &listed.workspaces {
                    println!(
                        "{}\t{}\t{}\tsharded={}\tconflict={}\tsparse={}",
                        workspace.name,
                        short_id(&workspace.commit_id),
                        short_id(&workspace.change_id),
                        workspace.sharded,
                        workspace.has_conflict,
                        workspace.sparse_paths.len()
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn check_status_name(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Queued => "queued",
        CheckStatus::Running => "running",
        CheckStatus::Passed => "passed",
        CheckStatus::Failed => "failed",
        CheckStatus::Cancelled => "cancelled",
    }
}

fn print_check_run(check: &CheckRun) {
    println!(
        "{}\t{}\treporter={}\tchange={}\tcommit={}",
        check.name,
        check_status_name(check.status),
        check.reporter,
        short_id(&check.change_id),
        short_id(&check.commit_id)
    );
}

fn validate_check_report_target(
    rev: Option<&str>,
    change_id: Option<&str>,
    commit_id: Option<&str>,
) -> Result<(), String> {
    let missing_value = [rev, change_id, commit_id]
        .into_iter()
        .flatten()
        .any(|value| value.trim().is_empty());
    if missing_value
        || change_id.is_some() != commit_id.is_some()
        || (rev.is_none() && change_id.is_none())
    {
        return Err(
            "td checks report needs --rev, or both --change-id and --commit-id".to_string(),
        );
    }
    Ok(())
}

fn run_checks_list(
    server: Option<&str>,
    rev: Option<&str>,
    change_id: Option<&str>,
    commit_id: Option<&str>,
    json: bool,
) -> ExitCode {
    let base_url = match resolve_repo_base_url(server) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match client.forge_list_checks(change_id, commit_id, rev) {
        Ok(listed) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&listed).unwrap());
            } else if listed.checks.is_empty() {
                println!("no checks");
            } else {
                for check in &listed.checks {
                    print_check_run(check);
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_checks_report(
    name: &str,
    status: CheckStatusChoice,
    rev: Option<&str>,
    change_id: Option<&str>,
    commit_id: Option<&str>,
    summary: Option<&str>,
    url: Option<&str>,
    duration_ms: Option<u64>,
    server: Option<&str>,
    json: bool,
) -> ExitCode {
    if let Err(error) = validate_check_report_target(rev, change_id, commit_id) {
        eprintln!("error: {error}");
        return ExitCode::FAILURE;
    }
    let base_url = match resolve_repo_base_url(server) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let (change_id, commit_id) = match (change_id, commit_id) {
        (Some(change_id), Some(commit_id)) => (change_id.to_string(), commit_id.to_string()),
        _ => {
            let Some(rev) = rev else {
                eprintln!(
                    "error: td checks report needs --rev, or both --change-id and --commit-id"
                );
                return ExitCode::FAILURE;
            };
            match client.forge_tree(rev, None, &[]) {
                Ok(tree) => (tree.change_id, tree.commit_id),
                Err(error) => {
                    eprintln!("error: {error:#}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };
    let request = ReportCheckRequest {
        name: name.to_string(),
        change_id,
        commit_id,
        status: status.into(),
        summary: summary.map(str::to_string),
        url: url.map(str::to_string),
        duration_ms,
    };
    match client.forge_report_check(&request) {
        Ok(run) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&run).unwrap());
            } else {
                print_check_run(&run);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_land(
    source: &str,
    server: Option<&str>,
    into: &str,
    allow_conflicts: bool,
    message: Option<&str>,
    json: bool,
) -> ExitCode {
    let base_url = match resolve_repo_base_url(server) {
        Ok(base_url) => base_url,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let client = match TandemClient::connect(&base_url) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("error: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let request = LandRequest {
        source: source.to_string(),
        target_bookmark: Some(into.to_string()),
        allow_conflicts: Some(allow_conflicts),
        message: message.map(str::to_string),
    };
    match client.forge_land(&request) {
        Ok(response) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&response).unwrap());
            } else {
                let (id, target) = (&response.landed_commit_id, &response.target_bookmark);
                if response.previous_commit_id.as_ref() == Some(id) {
                    println!("already landed: {target} stays at {id}");
                } else {
                    println!("landed {id} onto {target}");
                }
                let workspace = source.strip_prefix("workspace:");
                if let Some(workspace) = workspace.or(source.strip_prefix('@')) {
                    // The working copy still edits the commit that landed.
                    eprintln!(
                        "hint: before you edit workspace {workspace} with td again, run `td new` \
                         there, or the edit changes the landed commit"
                    );
                }
                if response.has_conflict {
                    eprintln!(
                        "warning: landed with conflicts: {}",
                        response.conflicted_paths.join(", ")
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

// ─── The workspace daemon ─────────────────────────────────────────────────────

fn run_workspace_daemon(
    workspace_path_str: &str,
    debounce_ms: Option<u64>,
    writer_ttl_seconds: u64,
) -> ExitCode {
    let settings = match load_user_settings_from_environment() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let options = DaemonOptions {
        workspace_path: std::path::PathBuf::from(workspace_path_str),
        debounce: resolve_debounce(debounce_ms),
        writer_ttl: std::time::Duration::from_secs(writer_ttl_seconds),
    };

    if let Err(e) = run_daemon(&settings, &options) {
        eprintln!("error: {e:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// How long ago a status was written, in words, for the line that says the
/// daemon behind it is gone.
fn age_of(updated_at_unix_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0);
    let Some(ms) = now.checked_sub(updated_at_unix_ms) else {
        return "at a time this machine's clock is behind".to_string();
    };
    let seconds = ms / 1_000;
    match seconds {
        0 => "less than a second ago".to_string(),
        1 => "1 second ago".to_string(),
        2..=90 => format!("{seconds} seconds ago"),
        _ => format!("{} minutes ago", seconds / 60),
    }
}

fn run_daemon_status(workspace_path_str: &str, json: bool) -> ExitCode {
    let root = match Path::new(workspace_path_str).canonicalize() {
        Ok(root) => root,
        Err(e) => {
            eprintln!("error: cannot resolve {workspace_path_str}: {e}");
            return ExitCode::FAILURE;
        }
    };

    match read_status(&root) {
        Ok(status) => {
            // The file is what the daemon last said, not proof it is still
            // there to say it. A killed daemon leaves a status claiming the
            // writer role and a fresh workspace, and reporting that as current
            // is how a person concludes their machine is publishing when it is
            // not.
            let running = is_running(&status);
            if json {
                let mut value = serde_json::to_value(&status).unwrap();
                if let Some(object) = value.as_object_mut() {
                    object.insert("running".to_string(), serde_json::Value::Bool(running));
                }
                println!("{}", serde_json::to_string_pretty(&value).unwrap());
            } else if !running {
                println!("workspace: {}", status.workspace);
                println!("  Root:      {}", status.workspace_root);
                println!(
                    "  Daemon:    not running — process {} is gone. What follows is what it said \
                     last, {}.",
                    status.pid,
                    age_of(status.updated_at_unix_ms)
                );
                println!("  Published: {} operations", status.published_ops);
                if let Some(op) = status.last_published_op.as_deref() {
                    println!("  Last op:   {op}");
                }
                println!("  Start one with `td daemon {}`.", status.workspace_root);
            } else {
                println!("workspace: {}", status.workspace);
                println!("  Root:      {}", status.workspace_root);
                println!("  Server:    {}", status.server);
                println!("  PID:       {}", status.pid);
                println!("  Debounce:  {}ms", status.debounce_ms);
                println!("  Published: {} operations", status.published_ops);
                if let Some(op) = status.last_published_op.as_deref() {
                    println!("  Last op:   {op}");
                }
                println!(
                    "  Writer:    {}",
                    if status.writer {
                        "held".to_string()
                    } else {
                        format!(
                            "not held ({})",
                            status.writer_detail.as_deref().unwrap_or("unknown")
                        )
                    }
                );
                println!("  Stale:     {}", status.stale);
                if status.stale {
                    println!(
                        "  The heads moved elsewhere. Run `td workspace update-stale` when \
                         you want the files moved — nothing does it for you."
                    );
                }
            }
            if running {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            if json {
                println!("{{\"running\":false}}");
            } else {
                eprintln!("error: {e:#}");
            }
            ExitCode::FAILURE
        }
    }
}

// ─── jj CLI mode ──────────────────────────────────────────────────────────────

/// `workspace update-stale` is the stock command. This only fills the cache for
/// it, so that jj does not read a large update one object at a time.
async fn prefetch_before_update_stale(
    ui: &mut jj_cli::ui::Ui,
    command: &jj_cli::cli_util::CommandHelper,
    dispatch: jj_cli::cli_util::BoxedAsyncCliDispatch<'_>,
) -> Result<(), jj_cli::command_error::CommandError> {
    if names_update_stale(command.matches()) {
        // The command itself reports a workspace that does not load.
        if let Ok(workspace) = command.load_workspace() {
            jj_tandem_workspace::prefetch_stale_checkout(&workspace).await;
        }
    }
    dispatch.call(ui, command).await
}

fn names_update_stale(matches: &clap::ArgMatches) -> bool {
    matches
        .subcommand_matches("workspace")
        .is_some_and(|workspace| workspace.subcommand_name() == Some("update-stale"))
}

fn run_jj() -> ExitCode {
    use jj_cli::cli_util::CliRunner;

    CliRunner::init()
        .version(env!("CARGO_PKG_VERSION"))
        .add_store_factories(jj_tandem_client::tandem_factories())
        .add_dispatch_hook(prefetch_before_update_stale)
        .run()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_json_reports_resolved_change_and_commit_ids() {
        let cli =
            Cli::try_parse_from(["td", "checkout", "forge.ts.net/monorepo", "--json"]).unwrap();
        let Some(Commands::Checkout { json, dir, .. }) = cli.command else {
            panic!("expected checkout");
        };
        assert!(json);
        let summary = CheckoutSummary {
            change_id: "change".into(),
            commit_id: "commit".into(),
            files_written: 2,
            symlinks_written: 1,
            objects_fetched: 3,
        };
        let output = format_checkout(&summary, &dir, json);
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["changeId"], "change");
        assert_eq!(value["commitId"], "commit");
        assert_eq!(
            format_checkout(&summary, &dir, false),
            "Checked out commit into . (2 files, 1 symlinks, 3 objects fetched)"
        );
    }

    #[test]
    fn cli_parses_sparse_clone_and_step_two_commands() {
        let cli = Cli::try_parse_from([
            "td",
            "clone",
            "http://127.0.0.1:13013/repos/monorepo",
            "work",
            "--workspace",
            "agent-a",
            "--sparse",
            "services/api",
            "--sparse",
            "docs",
        ])
        .expect("parse clone");
        match cli.command {
            Some(Commands::Clone {
                server,
                dir,
                workspace,
                create,
                sparse,
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013/repos/monorepo");
                assert_eq!(dir, "work");
                assert_eq!(workspace.as_deref(), Some("agent-a"));
                assert!(!create);
                assert_eq!(sparse, vec!["services/api".to_string(), "docs".to_string()]);
            }
            _ => panic!("expected clone"),
        }

        let cli = Cli::try_parse_from([
            "td",
            "checkout",
            "http://127.0.0.1:13013/repos/monorepo",
            "ci-out",
            "--rev",
            "main",
            "--sparse",
            "services/api",
            "--allow-conflicts",
        ])
        .expect("parse checkout");
        match cli.command {
            Some(Commands::Checkout {
                server,
                dir,
                rev,
                sparse,
                allow_conflicts,
                json,
            }) => {
                assert!(!json);
                assert_eq!(server, "http://127.0.0.1:13013/repos/monorepo");
                assert_eq!(dir, "ci-out");
                assert_eq!(rev, "main");
                assert_eq!(sparse, vec!["services/api".to_string()]);
                assert!(allow_conflicts);
            }
            _ => panic!("expected checkout"),
        }

        let cli = Cli::try_parse_from([
            "td",
            "search",
            "needle",
            "--server",
            "http://127.0.0.1:13013",
            "--rev",
            "dev",
            "--path",
            "services/api",
            "--regex",
            "--limit",
            "5",
            "--json",
        ])
        .expect("parse search");
        match cli.command {
            Some(Commands::Search {
                query,
                server,
                rev,
                path,
                regex,
                limit,
                json,
            }) => {
                assert_eq!(query, "needle");
                assert_eq!(server.as_deref(), Some("http://127.0.0.1:13013"));
                assert_eq!(rev, "dev");
                assert_eq!(path.as_deref(), Some("services/api"));
                assert!(regex);
                assert_eq!(limit, 5);
                assert!(json);
            }
            _ => panic!("expected search"),
        }

        let cli = Cli::try_parse_from(["td", "workspaces", "--json"]).expect("parse workspaces");
        match cli.command {
            Some(Commands::Workspaces { server, json }) => {
                assert!(server.is_none());
                assert!(json);
            }
            _ => panic!("expected workspaces"),
        }

        let cli = Cli::try_parse_from([
            "td",
            "land",
            "workspace:agent-1",
            "--server",
            "http://127.0.0.1:13013/repos/monorepo",
            "--into",
            "release",
            "--allow-conflicts",
            "--message",
            "land it",
            "--json",
        ])
        .expect("parse land");
        match cli.command {
            Some(Commands::Land {
                source,
                server,
                into,
                allow_conflicts,
                message,
                json,
            }) => {
                assert_eq!(source, "workspace:agent-1");
                assert_eq!(
                    server.as_deref(),
                    Some("http://127.0.0.1:13013/repos/monorepo")
                );
                assert_eq!(into, "release");
                assert!(allow_conflicts);
                assert_eq!(message.as_deref(), Some("land it"));
                assert!(json);
            }
            _ => panic!("expected land"),
        }
    }

    #[test]
    fn resolve_repo_base_url_parses_addresses_and_reports_missing_server() {
        let tmp = tempfile::tempdir().expect("temp dir");
        assert_eq!(
            resolve_repo_base_url_from(Some("http://127.0.0.1:13013/repos/monorepo"), tmp.path())
                .expect("explicit URL"),
            "http://127.0.0.1:13013/repos/monorepo"
        );
        assert_eq!(
            resolve_repo_base_url_from(Some("127.0.0.1:13013"), tmp.path()).expect("host:port"),
            "http://127.0.0.1:13013"
        );
        assert_eq!(
            resolve_repo_base_url_from(Some("forge.ts.net/monorepo"), tmp.path())
                .expect("forge repository address"),
            "https://forge.ts.net/repos/monorepo"
        );

        let error = resolve_repo_base_url_from(None, tmp.path()).expect_err("no server");
        assert!(
            error.contains("--server") && error.contains("TANDEM_SERVER"),
            "missing-server error should name --server and TANDEM_SERVER: {error}"
        );

        let store = tmp.path().join(".jj/repo/store");
        std::fs::create_dir_all(&store).expect("create store dir");
        std::fs::write(
            store.join("server_address"),
            "http://127.0.0.1:4242/repos/monorepo",
        )
        .expect("write server address");
        let nested = tmp.path().join("a/b");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        assert_eq!(
            resolve_repo_base_url_from(None, &nested).expect("linked server"),
            "http://127.0.0.1:4242/repos/monorepo"
        );

        // A nested jj repository must not inherit the outer forge for land/checks.
        std::fs::create_dir_all(nested.join(".jj/repo/store")).unwrap();
        let error = resolve_repo_base_url_from(None, &nested).unwrap_err();
        assert!(error.contains("--server") && error.contains("TANDEM_SERVER"));
    }

    #[test]
    fn cli_parses_checks_list_and_report_commands() {
        let cli = Cli::try_parse_from([
            "td",
            "checks",
            "list",
            "--server",
            "http://127.0.0.1:13013/repos/monorepo",
            "--rev",
            "main",
            "--change-id",
            "cc",
            "--commit-id",
            "dd",
            "--json",
        ])
        .expect("parse checks list");
        match cli.command {
            Some(Commands::Checks {
                command:
                    ChecksCommands::List {
                        server,
                        rev,
                        change_id,
                        commit_id,
                        json,
                    },
            }) => {
                assert_eq!(
                    server.as_deref(),
                    Some("http://127.0.0.1:13013/repos/monorepo")
                );
                assert_eq!(rev.as_deref(), Some("main"));
                assert_eq!(change_id.as_deref(), Some("cc"));
                assert_eq!(commit_id.as_deref(), Some("dd"));
                assert!(json);
            }
            _ => panic!("expected checks list"),
        }

        let cli = Cli::try_parse_from([
            "td",
            "checks",
            "report",
            "--server",
            "http://127.0.0.1:13013/repos/monorepo",
            "--name",
            "unit",
            "--status",
            "passed",
            "--rev",
            "main",
            "--change-id",
            "cc",
            "--commit-id",
            "dd",
            "--summary",
            "all green",
            "--url",
            "https://ci.example.test/run/1",
            "--duration-ms",
            "123",
            "--json",
        ])
        .expect("parse checks report");
        match cli.command {
            Some(Commands::Checks {
                command:
                    ChecksCommands::Report {
                        name,
                        status,
                        rev,
                        change_id,
                        commit_id,
                        summary,
                        url,
                        duration_ms,
                        server,
                        json,
                    },
            }) => {
                assert_eq!(name, "unit");
                assert_eq!(status, CheckStatusChoice::Passed);
                assert_eq!(CheckStatus::from(status), CheckStatus::Passed);
                assert_eq!(rev.as_deref(), Some("main"));
                assert_eq!(change_id.as_deref(), Some("cc"));
                assert_eq!(commit_id.as_deref(), Some("dd"));
                assert_eq!(summary.as_deref(), Some("all green"));
                assert_eq!(url.as_deref(), Some("https://ci.example.test/run/1"));
                assert_eq!(duration_ms, Some(123));
                assert_eq!(
                    server.as_deref(),
                    Some("http://127.0.0.1:13013/repos/monorepo")
                );
                assert!(json);
            }
            _ => panic!("expected checks report"),
        }

        for (choice, expected) in [
            (CheckStatusChoice::Queued, CheckStatus::Queued),
            (CheckStatusChoice::Running, CheckStatus::Running),
            (CheckStatusChoice::Passed, CheckStatus::Passed),
            (CheckStatusChoice::Failed, CheckStatus::Failed),
            (CheckStatusChoice::Cancelled, CheckStatus::Cancelled),
        ] {
            assert_eq!(CheckStatus::from(choice), expected);
        }
    }

    #[test]
    fn checks_report_missing_ids_and_server_errors_do_not_need_a_server() {
        for (rev, change_id, commit_id) in [
            (None, None, None),
            (None, Some("cc"), None),
            (None, None, Some("dd")),
            (Some("main"), Some("cc"), None),
            (Some("main"), None, Some("dd")),
            (Some(""), None, None),
            (None, Some(""), Some("dd")),
        ] {
            let error = validate_check_report_target(rev, change_id, commit_id).unwrap_err();
            assert!(error.contains("--rev"), "{error}");
            assert!(error.contains("--change-id"), "{error}");
            assert!(error.contains("--commit-id"), "{error}");
        }
        assert!(validate_check_report_target(Some("main"), None, None).is_ok());
        assert!(validate_check_report_target(None, Some("cc"), Some("dd")).is_ok());
        assert!(validate_check_report_target(Some("main"), Some("cc"), Some("dd")).is_ok());

        let tmp = tempfile::tempdir().expect("temp dir");
        let error = resolve_repo_base_url_from(None, tmp.path()).expect_err("missing server");
        assert!(
            error.contains("--server") && error.contains("TANDEM_SERVER"),
            "missing-server error should name --server and TANDEM_SERVER: {error}"
        );
    }

    #[test]
    fn cli_parses_repo_status_and_compact_commands() {
        let cli = Cli::try_parse_from([
            "td",
            "repo",
            "status",
            "--server",
            "http://127.0.0.1:13013",
            "monorepo",
            "--json",
        ])
        .expect("parse repo status");
        match cli.command {
            Some(Commands::Repo {
                command: RepoCommands::Status { server, name, json },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
                assert_eq!(name.as_deref(), Some("monorepo"));
                assert!(json);
            }
            _ => panic!("expected repo status"),
        }

        let cli = Cli::try_parse_from([
            "td",
            "repo",
            "status",
            "--server",
            "http://127.0.0.1:13013/monorepo",
        ])
        .expect("parse repo status without name");
        match cli.command {
            Some(Commands::Repo {
                command: RepoCommands::Status { name, json, .. },
            }) => {
                assert!(name.is_none());
                assert!(!json);
            }
            _ => panic!("expected repo status"),
        }

        let cli = Cli::try_parse_from([
            "td",
            "repo",
            "compact",
            "--server",
            "http://127.0.0.1:13013",
            "monorepo",
            "--gc",
            "--json",
        ])
        .expect("parse repo compact");
        match cli.command {
            Some(Commands::Repo {
                command:
                    RepoCommands::Compact {
                        server,
                        name,
                        gc,
                        json,
                    },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
                assert_eq!(name.as_deref(), Some("monorepo"));
                assert!(gc);
                assert!(json);
            }
            _ => panic!("expected repo compact"),
        }
    }

    #[test]
    fn storage_base_url_resolution_validates_names_and_accepts_forge_or_single_repo_addresses() {
        assert_eq!(
            resolve_storage_base_url("http://127.0.0.1:13013", Some("monorepo"))
                .expect("forge name"),
            "http://127.0.0.1:13013/repos/monorepo"
        );
        assert_eq!(
            resolve_storage_base_url("https://forge.ts.net", Some("my.repo_2"))
                .expect("forge name"),
            "https://forge.ts.net/repos/my.repo_2"
        );
        assert_eq!(
            resolve_storage_base_url("http://127.0.0.1:13013/monorepo", None)
                .expect("repo address"),
            "http://127.0.0.1:13013/repos/monorepo"
        );
        assert_eq!(
            resolve_storage_base_url("http://127.0.0.1:13013/repos/monorepo", None)
                .expect("repos address"),
            "http://127.0.0.1:13013/repos/monorepo"
        );
        assert_eq!(
            resolve_storage_base_url("127.0.0.1:13013", None).expect("single repo address"),
            "http://127.0.0.1:13013"
        );

        for bad in ["BadName", "a/b", "-leading", "trailing-", "bad name"] {
            let error = resolve_storage_base_url("http://127.0.0.1:13013", Some(bad))
                .expect_err("invalid repository name");
            assert!(
                error.contains(bad) && error.contains("repository name"),
                "invalid-name error should name {bad:?}: {error}"
            );
        }
        let too_long = "x".repeat(65);
        let error = resolve_storage_base_url("http://127.0.0.1:13013", Some(&too_long))
            .expect_err("too-long repository name");
        assert!(error.contains("repository name"), "{error}");

        let error = resolve_storage_base_url("", None).expect_err("empty address");
        assert!(error.contains("address"), "{error}");
    }

    #[test]
    fn cli_parses_self_hosting_bundle_purge_and_compaction_flags() {
        let export = Cli::try_parse_from([
            "td",
            "repo",
            "export",
            "--server",
            "http://127.0.0.1:13013",
            "--name",
            "demo",
            "--rev",
            "main",
            "--branch",
            "backup",
            "--bundle",
            "--json",
            "./out.bundle",
        ])
        .expect("parse repo export");
        match export.command {
            Some(Commands::Repo {
                command:
                    RepoCommands::Export {
                        server,
                        name,
                        dest,
                        rev,
                        branch,
                        bundle,
                        json,
                    },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
                assert_eq!(name.as_deref(), Some("demo"));
                assert_eq!(dest, "./out.bundle");
                assert_eq!(rev.as_deref(), Some("main"));
                assert_eq!(branch.as_deref(), Some("backup"));
                assert!(bundle);
                assert!(json);
            }
            _ => panic!("expected repo export"),
        }

        let import = Cli::try_parse_from([
            "td",
            "repo",
            "import",
            "--server",
            "http://127.0.0.1:13013",
            "--server-local",
            "/srv/git/demo",
            "demo",
        ])
        .expect("parse repo import --server-local");
        match import.command {
            Some(Commands::Repo {
                command: RepoCommands::Import { server_local, .. },
            }) => assert!(server_local),
            _ => panic!("expected repo import"),
        }

        let delete = Cli::try_parse_from([
            "td",
            "repo",
            "delete",
            "--server",
            "http://127.0.0.1:13013",
            "--purge",
            "demo",
        ])
        .expect("parse repo delete --purge");
        match delete.command {
            Some(Commands::Repo {
                command: RepoCommands::Delete { purge, .. },
            }) => assert!(purge),
            _ => panic!("expected repo delete"),
        }

        let serve = Cli::try_parse_from([
            "td",
            "serve",
            "--listen",
            "127.0.0.1:13013",
            "--repo",
            "/tmp/repo",
            "--compact-interval-secs",
            "120",
        ])
        .expect("parse serve --compact-interval-secs");
        match serve.command {
            Some(Commands::Serve {
                compact_interval_secs,
                mirror_interval_secs,
                ..
            }) => {
                assert_eq!(compact_interval_secs, 120);
                assert_eq!(mirror_interval_secs, 30);
            }
            _ => panic!("expected serve"),
        }
    }

    #[test]
    fn cli_parses_repo_mirror_commands_and_mirror_interval_secs() {
        let status = Cli::try_parse_from([
            "td",
            "repo",
            "mirror",
            "status",
            "--server",
            "http://127.0.0.1:13013",
            "--name",
            "demo",
            "--json",
        ])
        .expect("parse repo mirror status");
        match status.command {
            Some(Commands::Repo {
                command:
                    RepoCommands::Mirror {
                        command: MirrorCommands::Status { server, name, json },
                    },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
                assert_eq!(name.as_deref(), Some("demo"));
                assert!(json);
            }
            _ => panic!("expected repo mirror status"),
        }

        let set = Cli::try_parse_from([
            "td",
            "repo",
            "mirror",
            "set",
            "--server",
            "http://127.0.0.1:13013/demo",
            "https://github.com/acme/demo.git",
            "--bookmark",
            "main",
            "--bookmark",
            "release",
            "--installation-id",
            "4242",
            "--force",
            "--disabled",
            "--json",
        ])
        .expect("parse repo mirror set");
        match set.command {
            Some(Commands::Repo {
                command:
                    RepoCommands::Mirror {
                        command:
                            MirrorCommands::Set {
                                server,
                                name,
                                target,
                                bookmarks,
                                installation_id,
                                force,
                                disabled,
                                json,
                            },
                    },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013/demo");
                assert!(name.is_none());
                assert_eq!(target, "https://github.com/acme/demo.git");
                assert_eq!(bookmarks, vec!["main".to_string(), "release".to_string()]);
                assert_eq!(installation_id, Some(4242));
                assert!(force);
                assert!(disabled);
                assert!(json);
            }
            _ => panic!("expected repo mirror set"),
        }

        let remove = Cli::try_parse_from([
            "td",
            "repo",
            "mirror",
            "remove",
            "--server",
            "http://127.0.0.1:13013",
            "--name",
            "demo",
        ])
        .expect("parse repo mirror remove");
        match remove.command {
            Some(Commands::Repo {
                command:
                    RepoCommands::Mirror {
                        command: MirrorCommands::Remove { server, name },
                    },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
                assert_eq!(name.as_deref(), Some("demo"));
            }
            _ => panic!("expected repo mirror remove"),
        }

        let sync = Cli::try_parse_from([
            "td",
            "repo",
            "mirror",
            "sync",
            "--server",
            "http://127.0.0.1:13013/demo",
            "--force",
            "--json",
        ])
        .expect("parse repo mirror sync");
        match sync.command {
            Some(Commands::Repo {
                command:
                    RepoCommands::Mirror {
                        command:
                            MirrorCommands::Sync {
                                server,
                                name,
                                force,
                                json,
                            },
                    },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013/demo");
                assert!(name.is_none());
                assert!(force);
                assert!(json);
            }
            _ => panic!("expected repo mirror sync"),
        }

        let serve = Cli::try_parse_from([
            "td",
            "serve",
            "--listen",
            "127.0.0.1:13013",
            "--repo",
            "/tmp/repo",
            "--mirror-interval-secs",
            "5",
        ])
        .expect("parse serve --mirror-interval-secs");
        match serve.command {
            Some(Commands::Serve {
                mirror_interval_secs,
                compact_interval_secs,
                ..
            }) => {
                assert_eq!(mirror_interval_secs, 5);
                assert_eq!(compact_interval_secs, 3600);
            }
            _ => panic!("expected serve"),
        }
    }

    #[test]
    fn parse_github_mirror_target_accepts_valid_and_rejects_invalid_inputs() {
        for (raw, expected_owner, expected_repo) in [
            ("acme/demo", "acme", "demo"),
            ("acme/demo.git", "acme", "demo"),
            ("https://github.com/acme/demo", "acme", "demo"),
            ("https://github.com/acme/demo.git", "acme", "demo"),
            ("http://github.com/acme/demo", "acme", "demo"),
            ("http://github.com/acme/demo.git", "acme", "demo"),
            (
                "  https://GITHUB.COM/my-org/my.repo_1.git  ",
                "my-org",
                "my.repo_1",
            ),
        ] {
            let (owner, repo) =
                parse_github_mirror_target(raw).unwrap_or_else(|e| panic!("{raw:?}: {e}"));
            assert_eq!(owner, expected_owner, "input {raw:?}");
            assert_eq!(repo, expected_repo, "input {raw:?}");
        }

        for invalid in [
            "",
            "   ",
            "acme",
            "acme/",
            "/demo",
            "acme/demo/extra",
            "acme/demo/",
            "https://github.com/acme/demo/tree/main",
            "https://github.com/acme/demo?tab=readme",
            "https://github.com/acme/demo#top",
            "acme/demo?foo=bar",
            "acme/demo#frag",
            "ssh://github.com/acme/demo.git",
            "git://github.com/acme/demo.git",
            "https://gitlab.com/acme/demo.git",
            "https://github.com/acme",
            "-bad/demo",
            "bad--owner/demo",
            "acme/..",
            "acme/demo.git.git",
        ] {
            assert!(
                parse_github_mirror_target(invalid).is_err(),
                "expected invalid target {invalid:?} to fail"
            );
        }
    }

    #[test]
    fn cli_parses_github_commands_and_serve_state_dir() {
        let status = Cli::try_parse_from([
            "td",
            "github",
            "status",
            "--server",
            "http://127.0.0.1:13013",
            "--json",
        ])
        .expect("parse github status");
        match status.command {
            Some(Commands::Github {
                command: GithubCommands::Status { server, json },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
                assert!(json);
            }
            _ => panic!("expected github status"),
        }

        let setup = Cli::try_parse_from([
            "td",
            "github",
            "setup",
            "--server",
            "http://127.0.0.1:13013",
            "--org",
            "acme",
            "--name",
            "Acme Forge",
            "--open",
            "--wait",
            "--json",
        ])
        .expect("parse github setup");
        match setup.command {
            Some(Commands::Github {
                command:
                    GithubCommands::Setup {
                        server,
                        org,
                        name,
                        open,
                        wait,
                        json,
                    },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
                assert_eq!(org.as_deref(), Some("acme"));
                assert_eq!(name.as_deref(), Some("Acme Forge"));
                assert!(open);
                assert!(wait);
                assert!(json);
            }
            _ => panic!("expected github setup"),
        }

        let disconnect = Cli::try_parse_from([
            "td",
            "github",
            "disconnect",
            "--server",
            "http://127.0.0.1:13013",
        ])
        .expect("parse github disconnect");
        match disconnect.command {
            Some(Commands::Github {
                command: GithubCommands::Disconnect { server },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
            }
            _ => panic!("expected github disconnect"),
        }

        let serve = Cli::try_parse_from([
            "td",
            "serve",
            "--listen",
            "127.0.0.1:13013",
            "--repo",
            "/tmp/repo",
            "--state-dir",
            "/var/lib/tandem",
        ])
        .expect("parse serve --state-dir");
        match serve.command {
            Some(Commands::Serve { state_dir, .. }) => {
                assert_eq!(state_dir.as_deref(), Some(Path::new("/var/lib/tandem")));
            }
            _ => panic!("expected serve"),
        }
    }

    #[test]
    fn build_github_setup_url_encodes_query_parameters() {
        assert_eq!(
            build_github_setup_url("https://forge.ts.net/api/github/setup", None, None),
            "https://forge.ts.net/api/github/setup"
        );
        assert_eq!(
            build_github_setup_url(
                "https://forge.ts.net/api/github/setup",
                Some("acme-org"),
                Some("My Forge & CI")
            ),
            "https://forge.ts.net/api/github/setup?org=acme-org&name=My%20Forge%20%26%20CI"
        );
        assert_eq!(
            build_github_setup_url(
                "https://forge.ts.net/api/github/setup?existing=1",
                Some("acme"),
                None
            ),
            "https://forge.ts.net/api/github/setup?existing=1&org=acme"
        );
    }

    #[test]
    fn land_rejects_empty_targets_instead_of_defaulting_to_main() {
        for args in [
            ["td", "land", "source", "--into", ""],
            ["td", "land", "", "--into", "main"],
        ] {
            assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn import_rejects_mirror_options_without_a_mirror() {
        for extra in [vec!["--force"], vec!["--bookmark", "main"]] {
            let mut args = vec![
                "td",
                "repo",
                "import",
                "--server",
                "host",
                "github:org/repo",
            ];
            args.extend(extra);
            let err = Cli::try_parse_from(args).err().expect("requires mirror");
            assert!(err.to_string().contains("--mirror"), "{err}");
        }
    }

    #[test]
    fn cli_parses_github_import_and_mirror_flags() {
        let import_default = Cli::try_parse_from([
            "td",
            "repo",
            "import",
            "--server",
            "http://127.0.0.1:13013",
            "github:acme/Widget",
        ])
        .expect("parse github import without explicit name");
        match import_default.command {
            Some(Commands::Repo {
                command:
                    RepoCommands::Import {
                        server,
                        path,
                        name,
                        branch,
                        server_local,
                        mirror,
                        bookmarks,
                        installation_id,
                        force,
                        json,
                    },
            }) => {
                assert_eq!(server, "http://127.0.0.1:13013");
                assert_eq!(path, "github:acme/Widget");
                assert!(name.is_none());
                assert!(branch.is_none());
                assert!(!server_local);
                assert!(!mirror);
                assert!(bookmarks.is_empty());
                assert!(installation_id.is_none());
                assert!(!force);
                assert!(!json);
            }
            _ => panic!("expected repo import"),
        }

        let import_mirror = Cli::try_parse_from([
            "td",
            "repo",
            "import",
            "--server",
            "http://127.0.0.1:13013",
            "https://github.com/acme/widget.git",
            "custom-name",
            "--branch",
            "main",
            "--mirror",
            "--bookmark",
            "main",
            "--bookmark",
            "release",
            "--installation-id",
            "4242",
            "--force",
            "--json",
        ])
        .expect("parse github import with mirror flags");
        match import_mirror.command {
            Some(Commands::Repo {
                command:
                    RepoCommands::Import {
                        path,
                        name,
                        branch,
                        mirror,
                        bookmarks,
                        installation_id,
                        force,
                        json,
                        ..
                    },
            }) => {
                assert_eq!(path, "https://github.com/acme/widget.git");
                assert_eq!(name.as_deref(), Some("custom-name"));
                assert_eq!(branch.as_deref(), Some("main"));
                assert!(mirror);
                assert_eq!(bookmarks, vec!["main".to_string(), "release".to_string()]);
                assert_eq!(installation_id, Some(4242));
                assert!(force);
                assert!(json);
            }
            _ => panic!("expected repo import"),
        }
    }

    #[test]
    fn parse_github_import_source_accepts_github_and_local_and_rejects_malformed() {
        for (raw, expected_owner, expected_repo) in [
            ("github:acme/widget", "acme", "widget"),
            ("github:acme/widget.git", "acme", "widget"),
            ("GITHUB:my-org/my.repo_1.git", "my-org", "my.repo_1"),
            ("https://github.com/acme/widget", "acme", "widget"),
            ("https://github.com/acme/widget.git", "acme", "widget"),
            ("http://github.com/acme/widget", "acme", "widget"),
            ("http://github.com/acme/widget.git", "acme", "widget"),
        ] {
            let parsed = parse_github_import_source(raw)
                .unwrap_or_else(|e| panic!("{raw:?}: {e}"))
                .unwrap_or_else(|| panic!("expected Some for {raw:?}"));
            assert_eq!(
                parsed,
                (expected_owner.to_string(), expected_repo.to_string()),
                "input {raw:?}"
            );
        }

        for local in [
            "./existing-git",
            "/srv/git/demo",
            "../my-repo",
            "my-repo",
            "café/repo",
            "https://gitlab.com/acme/widget.git",
        ] {
            assert_eq!(
                parse_github_import_source(local).unwrap_or_else(|e| panic!("{local:?}: {e}")),
                None,
                "expected local path {local:?} to return None"
            );
        }

        for invalid in [
            "github:",
            "github:acme",
            "github:acme/",
            "github:/widget",
            "github:acme/widget/extra",
            "github:https://github.com/acme/widget",
            "github:acme/widget?tab=readme",
            "github:acme/widget#top",
            "github:-bad/widget",
            "https://github.com",
            "https://github.com/acme",
            "https://github.com/acme/widget/tree/main",
            "https://github.com/acme/widget?tab=readme",
            "http://github.com/acme/widget#top",
        ] {
            assert!(
                parse_github_import_source(invalid).is_err(),
                "expected malformed GitHub import source {invalid:?} to fail"
            );
        }
    }
}
