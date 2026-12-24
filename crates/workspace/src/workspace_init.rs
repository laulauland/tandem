//! Putting a tandem workspace on disk.
//!
//! This is the body of `tandem clone` (and of `tandem init`, its older
//! spelling). It lives in the library rather than in the CLI so that the
//! simulation harness can create its agents through the same code the product
//! runs — an in-process test that hand-rolls its own workspace setup is
//! testing the hand-rolled setup, not tandem.
//!
//! A clone either creates the workspace or attaches to one the server already
//! has. Attaching is what makes a workspace outlive the machine it was on: the
//! files come back from the last published snapshot, not from a fresh start.

use pollster::FutureExt as _;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use jj_lib::backend::CommitId;
use jj_lib::default_backend_factories::default_working_copy_factory;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::settings::UserSettings;
use jj_lib::signing_factory::signer_from_settings;
use jj_lib::working_copy::CheckoutStats;
use jj_lib::workspace::Workspace;
use prost::Message as _;

use jj_tandem_client::{backend, op_heads_store, op_store, TandemClient};
use jj_tandem_jj::{placeholder, proto_convert};

use crate::prefetch::prefetch_commit;

/// What `Workspace::init_with_factories` wants for each store it creates: a
/// closure from settings and a store path to a boxed implementation. Naming the
/// three shapes keeps the call site readable.
type BackendInit<'a> =
    &'a dyn Fn(
        &UserSettings,
        &Path,
    ) -> Result<Box<dyn jj_lib::backend::Backend>, jj_lib::backend::BackendInitError>;

type OpStoreInit<'a> =
    &'a dyn Fn(
        &UserSettings,
        &Path,
        jj_lib::op_store::RootOperationData,
    )
        -> Result<Box<dyn jj_lib::op_store::OpStore>, jj_lib::backend::BackendInitError>;

type OpHeadsInit<'a> = &'a dyn Fn(
    &UserSettings,
    &Path,
    &jj_lib::op_store::OperationId,
) -> Result<
    Box<dyn jj_lib::op_heads_store::OpHeadsStore>,
    jj_lib::backend::BackendInitError,
>;

/// Options that shape how a tandem workspace is put on disk.
#[derive(Debug, Clone, Default)]
pub struct CloneOptions {
    pub sparse_paths: Vec<String>,
}

/// Whether a clone made the workspace or found it already published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceOrigin {
    /// Nothing on the server spoke for this name, so the clone created it.
    Created,
    /// The server already had a working-copy commit for this name, and the
    /// clone materialized that instead of starting over.
    Attached,
}

impl WorkspaceOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkspaceOrigin::Created => "created",
            WorkspaceOrigin::Attached => "attached",
        }
    }
}

/// The environment variable that stops a clone halfway, where a kill would.
///
/// A clone of an existing name publishes two operations: the one jj's own
/// workspace creation makes, and the one that points the name at what it is
/// attaching to. Between them the server holds two heads that disagree about
/// this workspace, and that window is what [`published_workspace_head`] has to
/// survive. Only a test sets this; it leaves the process the way a kill would,
/// with the first operation published and the second one never written.
pub const ABORT_AFTER_WORKSPACE_INIT_ENV: &str = "TANDEM_TEST_ABORT_AFTER_WORKSPACE_INIT";

/// The commit a workspace's last published snapshot left on the server, if it
/// has one.
///
/// Asked before anything is written to disk, and for a reason: creating a jj
/// workspace publishes an operation that points the name at a fresh empty
/// commit, so after that the answer is always "a new one". The heads are read
/// rather than a repo loaded because there is no repo yet — a view carries the
/// working-copy commit of every workspace, so one read of one head answers it.
///
/// The heads do not always agree. A clone that died between its two operations
/// leaves the name pointing at its own fresh empty commit on one head and at
/// the last real snapshot on another, and a merge of the two would pick between
/// them by nothing better than iteration order — jj resolves a working-copy
/// pointer that moved on both sides by taking one side, because a working copy
/// has no ancestry argument to settle it with. So the disagreement is settled
/// here, on the one thing that distinguishes the two: an interrupted clone's
/// commit is the empty commit on the root commit that jj's workspace creation
/// makes, and a published snapshot is anything else. See
/// `tests/integration/clone.rs::a_clone_killed_between_its_two_operations_does_not_cost_the_next_one_its_files`.
fn published_workspace_head(server_addr: &str, workspace_name: &str) -> Result<Option<CommitId>> {
    let client = TandemClient::connect(server_addr)
        .with_context(|| format!("cannot reach the tandem server at {server_addr}"))?;
    let name = WorkspaceNameBuf::from(workspace_name.to_string());

    let heads = client
        .get_heads_state()
        .context("cannot read the server's operation heads")?;
    // The next operation of this workspace would take the place of that one in
    // the only record of it, and its files would not come back.
    if heads
        .unseen_workspaces
        .iter()
        .any(|name| name == workspace_name)
    {
        bail!(
            "workspace {workspace_name} has a saved operation that the server cannot read, so its \
             last files are not available and a clone could lose them; clone with another \
             workspace name"
        );
    }

    // jj reads all of them soon, to index the repository.
    client.prefetch_history(&heads, workspace_name);

    // Every distinct commit any head names for this workspace, in the order the
    // server listed the heads.
    let mut candidates: Vec<CommitId> = Vec::new();
    for head in &heads.heads {
        if let Some(commit_id) = workspace_commit_at(&client, head, &name)? {
            if !candidates.contains(&commit_id) {
                candidates.push(commit_id);
            }
        }
    }

    match candidates.len() {
        0 => return Ok(None),
        // The ordinary case, and the only one that costs nothing extra: every
        // head that speaks for this name says the same thing.
        1 => return Ok(Some(candidates.remove(0))),
        _ => {}
    }

    // The heads disagree. Drop the ones that are an unfinished clone's
    // placeholder — if that leaves anything, it is the real snapshot.
    let mut real = Vec::new();
    for candidate in &candidates {
        if !is_fresh_workspace_placeholder(&client, candidate)
            .context("cannot read a working-copy commit the server named")?
        {
            real.push(candidate.clone());
        }
    }

    // Two saves that no operation has merged. The record of the workspace names
    // the last one that arrived.
    let mut last_save = None;
    if real.len() > 1 {
        if let Some(operation) = heads.workspace_heads.get(workspace_name) {
            last_save = workspace_commit_at(&client, operation, &name)?;
        }
    }
    let chosen = last_save
        .as_ref()
        .filter(|commit| real.contains(commit))
        .or_else(|| real.first())
        .or_else(|| candidates.first());
    if real.len() != candidates.len() {
        eprintln!(
            "note: {} operation heads disagree about workspace {workspace_name}; attaching to the \
             last published snapshot and ignoring {} placeholder(s) left by an interrupted clone",
            candidates.len(),
            candidates.len() - real.len()
        );
    }
    Ok(chosen.cloned())
}

/// The commit that a workspace has at an operation.
fn workspace_commit_at(
    client: &TandemClient,
    operation: &[u8],
    name: &WorkspaceNameBuf,
) -> Result<Option<CommitId>> {
    // The synthetic root has no stored operation/view or workspace pointer.
    if operation == client.repo_info().root_operation_id {
        return Ok(None);
    }
    let operation_bytes = client
        .get_operation(operation)
        .context("cannot read an operation the server named as a head")?;
    let operation_proto =
        jj_tandem_jj::protos::simple_op_store::Operation::decode(&*operation_bytes)
            .context("cannot decode an operation")?;
    let operation =
        proto_convert::operation_from_proto(operation_proto).context("cannot read operation")?;

    let view_bytes = client
        .get_view(operation.view_id.as_bytes())
        .context("cannot read the view an operation points at")?;
    let view_proto = jj_tandem_jj::protos::simple_op_store::View::decode(&*view_bytes)
        .context("cannot decode a view")?;
    let view = proto_convert::view_from_proto(view_proto).context("cannot read view")?;
    Ok(view.wc_commit_ids.get(name).cloned())
}

/// Whether a commit is the placeholder jj's workspace creation makes, rather
/// than something a workspace published.
///
/// The rule itself is [`jj_tandem_jj::placeholder`]; this is the client's way of
/// bringing a commit to it, over HTTP and without a repo.
fn is_fresh_workspace_placeholder(client: &TandemClient, commit_id: &CommitId) -> Result<bool> {
    let info = client.repo_info();
    if commit_id.as_bytes() == info.root_commit_id.as_slice() {
        // The root commit itself is nobody's published snapshot either.
        return Ok(true);
    }
    let data = client
        .get_object(jj_tandem_protocol::wire::KIND_COMMIT, commit_id.as_bytes())
        .with_context(|| format!("cannot read commit {}", commit_id.hex()))?;
    let commit = jj_tandem_jj::protos::simple_store::Commit::decode(&*data)
        .with_context(|| format!("cannot decode commit {}", commit_id.hex()))?;
    let parents: Vec<&[u8]> = commit.parents.iter().map(Vec::as_slice).collect();
    let root_tree: Vec<&[u8]> = commit.root_tree.iter().map(Vec::as_slice).collect();
    Ok(placeholder::is_fresh_workspace_placeholder(
        &commit.description,
        &parents,
        &root_tree,
        &info.root_commit_id,
        &info.empty_tree_id,
    ))
}

/// Create a tandem workspace at `workspace_path` and give it a working-copy
/// commit in the same context as the server's default workspace.
///
/// The older spelling of [`clone_tandem_workspace`], kept because `tandem
/// init` and the simulation harness both still say it.
pub fn init_tandem_workspace(
    settings: &UserSettings,
    server_addr: &str,
    workspace_name: &str,
    workspace_path: &Path,
) -> Result<PathBuf> {
    let (path, _origin) =
        clone_tandem_workspace(settings, server_addr, workspace_name, workspace_path)?;
    Ok(path)
}

/// Validate sparse paths before any local file or network work happens.
pub fn parse_sparse_paths(sparse_paths: &[String]) -> Result<Vec<RepoPathBuf>> {
    let mut parsed = Vec::with_capacity(sparse_paths.len());
    for raw in sparse_paths {
        if raw.is_empty() {
            bail!("invalid sparse path: path must not be empty");
        }
        let path = RepoPathBuf::from_relative_path(Path::new(raw))
            .map_err(|e| anyhow!("invalid sparse path `{raw}`: {e}"))?;
        parsed.push(path);
    }
    Ok(parsed)
}

fn materialize_workspace_checkout(
    workspace: &mut Workspace,
    operation_id: jj_lib::op_store::OperationId,
    target_commit: &jj_lib::commit::Commit,
    sparse_repo_paths: &[RepoPathBuf],
) -> Result<()> {
    if sparse_repo_paths.is_empty() {
        prefetch_commit(target_commit, &[RepoPathBuf::root()]);
        let stats = workspace
            .check_out(operation_id, None, target_commit)
            .block_on()
            .context("cannot materialize the working copy")?;
        return ensure_complete(&stats);
    }

    prefetch_commit(target_commit, sparse_repo_paths);
    let mut locked_ws = workspace
        .start_working_copy_mutation()
        .block_on()
        .context("lock working copy for sparse checkout")?;
    locked_ws
        .locked_wc()
        .set_sparse_patterns(sparse_repo_paths.to_vec())
        .block_on()
        .context("set sparse patterns before checkout")?;
    let stats = locked_ws
        .locked_wc()
        .check_out(target_commit)
        .block_on()
        .context("materialize sparse working copy")?;
    locked_ws
        .finish(operation_id)
        .block_on()
        .context("finish sparse working copy checkout")?;
    ensure_complete(&stats)
}

/// jj does not write over a file that is in the way of a checkout. It leaves
/// the file, counts it, and reports success.
fn ensure_complete(stats: &CheckoutStats) -> Result<()> {
    anyhow::ensure!(
        stats.skipped_files == 0,
        "the working copy is not complete: {} files of the checkout were not written, because \
         the destination already had something at their paths; clone into an empty directory",
        stats.skipped_files
    );
    Ok(())
}

/// Put the workspace named `workspace_name` on disk at `workspace_path` and
/// materialize its files with the default options.
///
/// See [`clone_tandem_workspace_with_options`].
pub fn clone_tandem_workspace(
    settings: &UserSettings,
    server_addr: &str,
    workspace_name: &str,
    workspace_path: &Path,
) -> Result<(PathBuf, WorkspaceOrigin)> {
    clone_tandem_workspace_with_options(
        settings,
        server_addr,
        workspace_name,
        workspace_path,
        CloneOptions::default(),
    )
}

/// Put the workspace named `workspace_name` on disk at `workspace_path` and
/// materialize its files.
///
/// If the server already has a working-copy commit for the name, this attaches
/// to it: the files that come back are the ones the last published snapshot
/// held, byte for byte, wherever the machine that published them has gone.
/// Otherwise it creates the workspace where the server's default workspace
/// already is — not at the root commit, or every agent would begin on its own
/// island and the first publish would look like a fork.
///
/// When `options.sparse_paths` is not empty, only those paths are materialized
/// in the working copy. Sparse paths are validated before anything is written.
///
/// Returns the canonical path of the workspace and which of the two happened.
pub fn clone_tandem_workspace_with_options(
    settings: &UserSettings,
    server_addr: &str,
    workspace_name: &str,
    workspace_path: &Path,
    options: CloneOptions,
) -> Result<(PathBuf, WorkspaceOrigin)> {
    let sparse_repo_paths = parse_sparse_paths(&options.sparse_paths)?;

    std::fs::create_dir_all(workspace_path).context("cannot create workspace directory")?;
    let workspace_path = workspace_path
        .canonicalize()
        .context("cannot resolve workspace path")?;

    let signer = signer_from_settings(settings).context("cannot create signer")?;

    // Asked before a byte is written, because creating the workspace below
    // publishes an operation that points this name at a new empty commit.
    let published_head = published_workspace_head(server_addr, workspace_name)
        .context("cannot ask the server whether this workspace already exists")?;

    let backend_addr = server_addr.to_string();
    let op_store_addr = server_addr.to_string();
    let op_heads_addr = server_addr.to_string();
    let op_heads_name = workspace_name.to_string();

    let backend_init: BackendInit = &|_settings, store_path| {
        Ok(Box::new(backend::TandemBackend::init(
            store_path,
            &backend_addr,
        )?))
    };

    let op_store_init: OpStoreInit = &|_settings, store_path, root_data| {
        Ok(Box::new(op_store::TandemOpStore::init(
            store_path,
            &op_store_addr,
            root_data,
        )?))
    };

    let op_heads_init: OpHeadsInit = &|_settings, store_path, _root_id| {
        Ok(Box::new(op_heads_store::TandemOpHeadsStore::init(
            store_path,
            &op_heads_addr,
            &op_heads_name,
        )?))
    };

    let workspace_name_buf = WorkspaceNameBuf::from(workspace_name.to_string());
    let (mut workspace, repo) = Workspace::init_with_factories(
        settings,
        &workspace_path,
        &workspace_name_buf,
        &jj_lib::store_factories::StoreInitializers {
            backend: backend_init,
            op_store: op_store_init,
            op_heads_store: op_heads_init,
            ..jj_lib::default_backend_factories::default_store_initializers()
        },
        signer,
        &*default_working_copy_factory(),
    )
    .block_on()
    .context("workspace init failed")?;

    // The fault injector for the window between this clone's two operations.
    // `exit` and not an error: what it stands in for is the machine going away,
    // and an error would unwind and tidy up, which a kill does not.
    if std::env::var_os(ABORT_AFTER_WORKSPACE_INIT_ENV).is_some() {
        eprintln!("stopping after workspace init: {ABORT_AFTER_WORKSPACE_INIT_ENV} is set");
        std::process::exit(137);
    }

    // ── Attach ────────────────────────────────────────────────────────
    //
    // The name was already somebody's. Point the workspace back at the commit
    // that name last published and check it out: the files on disk are then
    // the last snapshot, which is the whole promise of re-cloning a workspace
    // somewhere else.
    //
    // The transaction starts from `repo` — what workspace creation just made —
    // and not from the server's merged head. That is a scope requirement and
    // not a preference. Creating the workspace published an operation pointing
    // this name at a fresh empty commit; moving the name off it retires that
    // commit, and a workspace-scoped capability may only retire a head some
    // *base* of the operation calls its own. In the merged head that base is
    // gone — the merge already resolved the name to the published commit — so
    // the same transaction built there reads as this workspace deleting
    // somebody else's head, and the server refuses it. Built here, the empty
    // commit is still this workspace's own, and retiring it is exactly what a
    // workspace-scoped capability is for. The operation lands as a sibling of
    // the published head and jj's own reconcile merges the two on the next
    // load, which is the normal way two workspaces publish at once.
    if let Some(published_head) = published_head {
        let existing_commit = repo
            .store()
            .get_commit(&published_head)
            .context("workspace attach failed: cannot load the published working-copy commit")?;

        let mut tx = repo.start_transaction();
        // `edit` and not `set_wc_commit`: it retires the empty commit creation
        // made, which the paragraph above is about. It only retires one that is
        // still empty and undescribed, so a directory somebody had already
        // written in keeps its work.
        tx.repo_mut()
            .edit(
                WorkspaceNameBuf::from(workspace_name.to_string()),
                &existing_commit,
            )
            .block_on()
            .context("workspace attach failed: cannot point the workspace at its last snapshot")?;
        tx.repo_mut()
            .rebase_descendants()
            .block_on()
            .context("workspace attach failed: cannot rebase rewritten descendants")?;
        let updated_repo = tx
            .commit(format!("attach workspace {workspace_name}"))
            .block_on()
            .context("workspace attach failed: cannot publish the attach operation")?;

        materialize_workspace_checkout(
            &mut workspace,
            updated_repo.op_id().clone(),
            &existing_commit,
            &sparse_repo_paths,
        )?;

        return Ok((workspace_path, WorkspaceOrigin::Attached));
    }

    // A new workspace starts where the server's default workspace already is,
    // not at the root commit — otherwise every agent would begin on its own
    // island and the first publish would look like a fork. Which means reading
    // the server's merged head, where the default workspace's pointer is.
    let head_repo = repo
        .loader()
        .load_at_head(None)
        .block_on()
        .context("workspace init failed: cannot load repository head")?;

    let source_parent_commits = match head_repo.view().get_wc_commit_id(WorkspaceName::DEFAULT) {
        Some(source_wc_commit_id) => {
            let source_wc_commit = head_repo
                .store()
                .get_commit(source_wc_commit_id)
                .context("workspace init failed: cannot load source workspace commit")?;
            let mut parents = Vec::new();
            for parent_id in source_wc_commit.parent_ids() {
                let parent = head_repo.store().get_commit(parent_id).with_context(|| {
                    format!(
                        "workspace init failed: cannot load source workspace parent {parent_id}"
                    )
                })?;
                parents.push(parent);
            }
            if parents.is_empty() {
                vec![head_repo.store().root_commit().block_on()]
            } else {
                parents
            }
        }
        None => vec![head_repo.store().root_commit().block_on()],
    };

    let merged_tree = pollster::block_on(jj_lib::rewrite::merge_commit_trees(
        head_repo.as_ref(),
        &source_parent_commits,
    ))
    .context("workspace init failed: cannot merge source workspace parents")?;

    let mut tx = head_repo.start_transaction();
    let parent_ids: Vec<CommitId> = source_parent_commits
        .iter()
        .map(|commit| commit.id().clone())
        .collect();
    let new_wc_commit = tx
        .repo_mut()
        .new_commit(parent_ids, merged_tree)
        .detach()
        .write(tx.repo_mut())
        .block_on()
        .context("workspace init failed: cannot create initial working-copy commit")?;

    tx.repo_mut()
        .edit(
            WorkspaceNameBuf::from(workspace_name.to_string()),
            &new_wc_commit,
        )
        .block_on()
        .context("workspace init failed: cannot move workspace to source context")?;
    tx.repo_mut()
        .rebase_descendants()
        .block_on()
        .context("workspace init failed: cannot rebase rewritten descendants")?;

    let updated_repo = tx
        .commit(format!(
            "create initial working-copy commit in workspace {workspace_name}"
        ))
        .block_on()
        .context("workspace init failed: cannot publish initial operation")?;

    materialize_workspace_checkout(
        &mut workspace,
        updated_repo.op_id().clone(),
        &new_wc_commit,
        &sparse_repo_paths,
    )?;

    Ok((workspace_path, WorkspaceOrigin::Created))
}

/// The jj configuration this machine's user has, as jj itself resolves it.
///
/// Anything that touches a workspace outside the jj CLI needs this: a commit
/// is signed and attributed from it, and a working copy is snapshotted under
/// the rules in it.
pub fn user_settings_from_environment() -> Result<UserSettings> {
    let config_env = jj_cli::config::ConfigEnv::from_environment();
    let mut raw_config =
        jj_cli::config::config_from_environment(jj_cli::config::default_config_layers());
    config_env
        .reload_user_config(&mut raw_config)
        .map_err(|e| anyhow::anyhow!("cannot load jj user config: {e}"))?;
    let resolved = config_env
        .resolve_config(&raw_config)
        .map_err(|e| anyhow::anyhow!("cannot resolve jj config: {e}"))?;
    UserSettings::from_config_and_home_dir(resolved, config_env.home_dir().map(ToOwned::to_owned))
        .map_err(|e| anyhow::anyhow!("cannot create settings: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_settings() -> UserSettings {
        UserSettings::from_config_and_home_dir(jj_lib::config::StackedConfig::with_defaults(), None)
            .expect("default settings")
    }

    #[test]
    fn sparse_path_validation_accepts_relative_paths_and_rejects_invalid_ones() {
        let parsed =
            parse_sparse_paths(&["src".to_string(), "src/lib".to_string(), ".".to_string()])
                .expect("valid sparse paths");
        assert_eq!(parsed.len(), 3);
        for bad in ["", "..", "../escape", "/abs/path"] {
            let error = parse_sparse_paths(&[bad.to_string()]).expect_err(bad);
            let message = format!("{error:#}");
            assert!(message.contains("invalid sparse path"), "{message}");
        }
    }

    #[test]
    fn invalid_clone_options_write_nothing_to_disk() {
        let settings = test_settings();
        let tmp = tempfile::tempdir().expect("temp dir");
        for bad in ["", "..", "/abs/path"] {
            let workspace_path = tmp.path().join("workspace");
            let error = clone_tandem_workspace_with_options(
                &settings,
                "127.0.0.1:1",
                "agent",
                &workspace_path,
                CloneOptions {
                    sparse_paths: vec![bad.to_string()],
                },
            )
            .expect_err("invalid sparse path");
            assert!(
                format!("{error:#}").contains("invalid sparse path"),
                "{error:#}"
            );
            assert!(
                !workspace_path.exists(),
                "no workspace directory may be created for sparse path {bad:?}"
            );
        }
    }
}
