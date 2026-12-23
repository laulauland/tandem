//! Tandem workspace creation, attachment, observation, and publication.

mod checkout;
mod daemon;
mod prefetch;
mod watch;
mod workspace_init;

#[cfg(test)]
#[path = "../../../testing/mock_server.rs"]
mod mock_server;

pub use checkout::{checkout_ephemeral, CheckoutSummary};
pub use daemon::{
    is_running, read_status, resolve_debounce, run_daemon, Daemon, DaemonOptions, DaemonStatus,
    SnapshotOutcome,
};
pub use prefetch::prefetch_stale_checkout;
pub use watch::run_watch;

pub use workspace_init::{
    clone_tandem_workspace, clone_tandem_workspace_with_options, init_tandem_workspace,
    parse_sparse_paths, user_settings_from_environment, CloneOptions, WorkspaceOrigin,
};
