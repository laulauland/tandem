//! Git bundle import and export bridge for self-hosted Tandem repositories.
//!
//! Exports always materialize reachable objects from the repository store
//! (including Storage v2 demand-paged segments) into a temporary Git
//! repository before invoking `git bundle create`, so cold-recovered hosts
//! with sparse local `.git/objects` directories still produce complete bundles.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use futures::io::Cursor;
use jj_lib::backend::{CommitId, TreeId, TreeValue};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::settings::UserSettings;
use prost::Message as _;

use jj_tandem_jj::git_object::{self, Kind};
use jj_tandem_jj::{proto_convert, protos};

use super::{
    storage_v2, to_hex, FaultPoints, HostResources, ImportLocalGitSummary, InvalidRequest,
    Repository,
};

impl Repository {
    /// Import a Git bundle into a fresh Tandem repository.
    pub fn import_git_bundle(
        settings: &UserSettings,
        repo_dir: std::path::PathBuf,
        bucket_spec: Option<&str>,
        bundle_bytes: &[u8],
        branch: Option<&str>,
    ) -> Result<(Self, ImportLocalGitSummary)> {
        Self::import_git_bundle_with_faults_and_budget(
            settings,
            repo_dir,
            bucket_spec,
            bundle_bytes,
            branch,
            FaultPoints::from_environment(),
            HostResources::new(crate::Directory::Cache),
        )
    }

    /// Import a Git bundle under an explicit fault set and host.
    pub fn import_git_bundle_with_faults_and_budget(
        settings: &UserSettings,
        repo_dir: std::path::PathBuf,
        bucket_spec: Option<&str>,
        bundle_bytes: &[u8],
        branch: Option<&str>,
        faults: Arc<FaultPoints>,
        host: HostResources,
    ) -> Result<(Self, ImportLocalGitSummary)> {
        if bundle_bytes.is_empty() {
            return Err(anyhow::Error::new(InvalidRequest(
                "Git bundle payload is empty".to_string(),
            )));
        }
        let temp = tempfile::TempDir::new().context("create temporary directory for Git bundle")?;
        let bundle_path = temp.path().join("import.bundle");
        let bare_dir = temp.path().join("bare.git");
        fs::write(&bundle_path, bundle_bytes)
            .with_context(|| format!("write temporary Git bundle {}", bundle_path.display()))?;

        let output = Command::new("git")
            .args(["clone", "--bare", "--quiet"])
            .arg(&bundle_path)
            .arg(&bare_dir)
            .output()
            .context("run git clone --bare on uploaded bundle")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("git clone exited with {}", output.status)
            } else {
                stderr
            };
            return Err(anyhow::Error::new(InvalidRequest(format!(
                "invalid Git bundle: {detail}"
            ))));
        }

        Self::import_local_git_with_faults_and_budget(
            settings,
            repo_dir,
            bucket_spec,
            &bare_dir,
            branch,
            faults,
            host,
        )
    }

    /// Export bookmarks (or a single resolved revision) as a Git bundle.
    pub fn export_git_bundle_sync(
        &self,
        rev: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<u8>> {
        let root_commit_id = self.store.root_commit_id().clone();
        let target_refs: Vec<(String, CommitId)> = if let Some(spec) = rev {
            let branch_name = validate_git_branch_name(branch.unwrap_or("main"))?;
            let commit = self.resolve_rev_to_commit(spec)?;
            if commit.id() == &root_commit_id {
                return Err(anyhow::Error::new(InvalidRequest(
                    "cannot export the synthetic root commit".to_string(),
                )));
            }
            vec![(format!("refs/heads/{branch_name}"), commit.id().clone())]
        } else {
            let loaded = self.load_head_repo()?;
            let bookmarks: BTreeMap<String, CommitId> = loaded
                .view()
                .local_bookmarks()
                .filter_map(|(name, target)| {
                    let id = target.as_normal()?;
                    if id == &root_commit_id {
                        return None;
                    }
                    Some((name.as_str().to_string(), id.clone()))
                })
                .collect();
            if !bookmarks.is_empty() {
                bookmarks
                    .into_iter()
                    .map(|(name, id)| (format!("refs/heads/{name}"), id))
                    .collect()
            } else {
                let mut heads: Vec<CommitId> = loaded
                    .view()
                    .heads()
                    .iter()
                    .filter(|id| *id != &root_commit_id)
                    .cloned()
                    .collect();
                heads.sort_by_key(|id| id.hex());
                match heads.len() {
                    0 => {
                        return Err(anyhow::Error::new(InvalidRequest(
                            "repository has no commits or bookmarks to export".to_string(),
                        )));
                    }
                    1 => vec![("refs/heads/main".to_string(), heads.pop().unwrap())],
                    _ => heads
                        .into_iter()
                        .enumerate()
                        .map(|(index, id)| (format!("refs/heads/head-{}", index + 1), id))
                        .collect(),
                }
            }
        };

        let (temp, git_dir) = self.materialize_git_refs_to_temp_repo(&target_refs)?;

        let bundle_path = temp.path().join("export.bundle");
        let mut bundle_cmd = Command::new("git");
        bundle_cmd
            .arg("--git-dir")
            .arg(&git_dir)
            .args(["bundle", "create"])
            .arg(&bundle_path)
            .arg("HEAD");
        for (ref_name, _) in &target_refs {
            bundle_cmd.arg(ref_name);
        }
        let output = bundle_cmd.output().context("run git bundle create")?;
        if !output.status.success() {
            bail!(
                "git bundle create failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        fs::read(&bundle_path)
            .with_context(|| format!("read generated Git bundle {}", bundle_path.display()))
    }

    /// Materialize the specified Git refs and their reachable objects from the
    /// repository store into a disposable jj/Git repository.
    pub(crate) fn materialize_git_refs_to_temp_repo(
        &self,
        target_refs: &[(String, CommitId)],
    ) -> Result<(tempfile::TempDir, std::path::PathBuf)> {
        if target_refs.is_empty() {
            return Err(anyhow::Error::new(InvalidRequest(
                "no Git refs specified for materialization".to_string(),
            )));
        }
        let root_commit_id = self.store.root_commit_id().clone();
        let temp = tempfile::TempDir::new().context("create temporary directory for Git export")?;
        let export_dir = temp.path().join("export");
        fs::create_dir_all(&export_dir)
            .with_context(|| format!("create export directory {}", export_dir.display()))?;
        Self::init_jj_git_repo(self.repo_loader.settings(), &export_dir)?;

        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let export_loader = factories
            .load_repo(self.repo_loader.settings(), &export_dir.join(".jj/repo"))
            .context("load temporary Git export repository")?;
        let export_backend = export_loader.store().backend();
        let source_git = self.git_backend()?;
        let export_git_backend = export_backend
            .downcast_ref::<jj_lib::git_backend::GitBackend>()
            .context("temporary export backend is not a Git backend")?;

        // The exact bytes, which jj may not write again. Only an object in jj's
        // own form can be without a local copy after it was read.
        let copy_raw = |kind, id: &[u8]| -> Result<bool> {
            let Some(raw) = storage_v2::local_git_object(source_git, kind, id) else {
                return Ok(false);
            };
            let written = git_object::write_raw(&export_git_backend.git_repo(), kind, &raw)?;
            anyhow::ensure!(
                written.as_bytes() == id,
                "exported {kind} {} hashed as {written}",
                to_hex(id)
            );
            Ok(true)
        };

        let commits = self.collect_commits_topological(
            target_refs.iter().map(|(_, id)| id.clone()),
            &root_commit_id,
        )?;
        let mut seen_trees: HashSet<Vec<u8>> = HashSet::new();
        let mut seen_files: HashSet<Vec<u8>> = HashSet::new();
        let mut seen_symlinks: HashSet<Vec<u8>> = HashSet::new();

        for commit_id in &commits {
            let commit = self
                .store
                .get_commit(commit_id)
                .map_err(|e| anyhow!("read commit {} for export: {e}", commit_id.hex()))?;
            let tree_order =
                self.collect_trees_postorder(commit.tree_ids().iter().cloned(), &mut seen_trees)?;
            for tree_id in tree_order {
                let tree_bytes = self
                    .get_object_sync("tree", tree_id.as_bytes())
                    .with_context(|| format!("read tree {} for export", tree_id.hex()))?;
                let tree_proto = protos::simple_store::Tree::decode(tree_bytes.as_slice())
                    .with_context(|| format!("decode tree {} for export", tree_id.hex()))?;
                let tree = proto_convert::tree_from_proto(tree_proto);
                for entry in tree.entries() {
                    match entry.value() {
                        TreeValue::File { id, .. } => {
                            if seen_files.insert(id.as_bytes().to_vec()) {
                                let data =
                                    self.get_object_sync("file", id.as_bytes()).with_context(
                                        || format!("read file {} for export", id.hex()),
                                    )?;
                                let mut cursor = Cursor::new(data);
                                let written = pollster::block_on(
                                    export_backend.write_file(RepoPath::root(), &mut cursor),
                                )
                                .map_err(|e| {
                                    anyhow!("write file {} to export repo: {e}", id.hex())
                                })?;
                                anyhow::ensure!(
                                    written == *id,
                                    "exported file {} hashed as {}",
                                    id.hex(),
                                    written.hex()
                                );
                            }
                        }
                        TreeValue::Symlink(id) => {
                            if seen_symlinks.insert(id.as_bytes().to_vec()) {
                                let data = self
                                    .get_object_sync("symlink", id.as_bytes())
                                    .with_context(|| {
                                        format!("read symlink {} for export", id.hex())
                                    })?;
                                let target = std::str::from_utf8(&data).with_context(|| {
                                    format!("symlink {} target is not UTF-8", id.hex())
                                })?;
                                let written = pollster::block_on(
                                    export_backend.write_symlink(RepoPath::root(), target),
                                )
                                .map_err(|e| {
                                    anyhow!("write symlink {} to export repo: {e}", id.hex())
                                })?;
                                anyhow::ensure!(
                                    written == *id,
                                    "exported symlink {} hashed as {}",
                                    id.hex(),
                                    written.hex()
                                );
                            }
                        }
                        TreeValue::Tree(_) | TreeValue::GitSubmodule(_) => {}
                    }
                }
                if copy_raw(Kind::Tree, tree_id.as_bytes())? {
                    continue;
                }
                let written_tree =
                    pollster::block_on(export_backend.write_tree(RepoPath::root(), &tree))
                        .map_err(|e| anyhow!("write tree {} to export repo: {e}", tree_id.hex()))?;
                anyhow::ensure!(
                    written_tree == tree_id,
                    "exported tree {} hashed as {}",
                    tree_id.hex(),
                    written_tree.hex()
                );
            }

            // With a conflict, the commit names a Git tree that only jj knows
            // how to make. To write the commit makes that tree too.
            let copied = copy_raw(Kind::Commit, commit_id.as_bytes())?;
            if !copied || !commit.tree_ids().is_resolved() {
                let commit_bytes = self
                    .get_object_sync("commit", commit_id.as_bytes())
                    .with_context(|| format!("read commit {} for export", commit_id.hex()))?;
                let commit_proto = protos::simple_store::Commit::decode(commit_bytes.as_slice())
                    .with_context(|| format!("decode commit {} for export", commit_id.hex()))?;
                let commit_data = proto_convert::commit_from_proto(commit_proto);
                let (written_id, _) = pollster::block_on(
                    export_backend.write_commit(commit_data, None),
                )
                .map_err(|e| anyhow!("write commit {} to export repo: {e}", commit_id.hex()))?;
                anyhow::ensure!(
                    copied || written_id == *commit_id,
                    "exported commit {} hashed as {}",
                    commit_id.hex(),
                    written_id.hex()
                );
            }
        }

        let git_dir = export_git_backend.git_repo_path().to_path_buf();
        for (ref_name, commit_id) in target_refs {
            run_git(&git_dir, &["update-ref", ref_name, &commit_id.hex()])
                .with_context(|| format!("update Git ref {ref_name}"))?;
        }
        let default_ref = target_refs
            .iter()
            .find(|(name, _)| name == "refs/heads/main")
            .or_else(|| {
                target_refs
                    .iter()
                    .find(|(name, _)| name == "refs/heads/master")
            })
            .unwrap_or(&target_refs[0])
            .0
            .as_str();
        run_git(&git_dir, &["symbolic-ref", "HEAD", default_ref])
            .with_context(|| format!("set HEAD to {default_ref}"))?;

        Ok((temp, git_dir))
    }

    fn collect_commits_topological(
        &self,
        roots: impl IntoIterator<Item = CommitId>,
        root_commit_id: &CommitId,
    ) -> Result<Vec<CommitId>> {
        enum Visit {
            Enter(CommitId),
            Emit(CommitId),
        }
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut order: Vec<CommitId> = Vec::new();
        let mut stack: Vec<Visit> = roots.into_iter().map(Visit::Enter).collect();
        while let Some(step) = stack.pop() {
            match step {
                Visit::Enter(id) => {
                    if &id == root_commit_id || !seen.insert(id.as_bytes().to_vec()) {
                        continue;
                    }
                    let commit = self
                        .store
                        .get_commit(&id)
                        .map_err(|e| anyhow!("read commit {} during export walk: {e}", id.hex()))?;
                    stack.push(Visit::Emit(id));
                    for parent in commit.parent_ids() {
                        if parent != root_commit_id {
                            stack.push(Visit::Enter(parent.clone()));
                        }
                    }
                }
                Visit::Emit(id) => order.push(id),
            }
        }
        Ok(order)
    }

    fn collect_trees_postorder(
        &self,
        roots: impl IntoIterator<Item = TreeId>,
        seen: &mut HashSet<Vec<u8>>,
    ) -> Result<Vec<TreeId>> {
        enum Visit {
            Enter(TreeId),
            Emit(TreeId),
        }
        let mut order: Vec<TreeId> = Vec::new();
        let mut stack: Vec<Visit> = roots.into_iter().map(Visit::Enter).collect();
        while let Some(step) = stack.pop() {
            match step {
                Visit::Enter(id) => {
                    if !seen.insert(id.as_bytes().to_vec()) {
                        continue;
                    }
                    let tree_bytes = self
                        .get_object_sync("tree", id.as_bytes())
                        .with_context(|| format!("read tree {} during export walk", id.hex()))?;
                    let tree_proto = protos::simple_store::Tree::decode(tree_bytes.as_slice())
                        .with_context(|| format!("decode tree {} during export walk", id.hex()))?;
                    let tree = proto_convert::tree_from_proto(tree_proto);
                    stack.push(Visit::Emit(id));
                    for entry in tree.entries() {
                        if let TreeValue::Tree(child) = entry.value() {
                            stack.push(Visit::Enter(child.clone()));
                        }
                    }
                }
                Visit::Emit(id) => order.push(id),
            }
        }
        Ok(order)
    }
}

pub(crate) fn validate_git_branch_name(name: &str) -> Result<String> {
    let invalid = |reason: &str| {
        Err(anyhow::Error::new(InvalidRequest(format!(
            "invalid Git branch name {name:?}: {reason}"
        ))))
    };
    if name.is_empty() {
        return invalid("must not be empty");
    }
    if name.starts_with('/') || name.ends_with('/') {
        return invalid("must not start or end with '/'");
    }
    if name.starts_with('.') || name.ends_with('.') {
        return invalid("must not start or end with '.'");
    }
    if name.ends_with(".lock") {
        return invalid("must not end with '.lock'");
    }
    if name.contains("..") || name.contains("@{") || name.contains("//") {
        return invalid("contains a forbidden sequence");
    }
    for ch in name.chars() {
        if ch.is_whitespace()
            || ch.is_control()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        {
            return invalid("contains a forbidden character");
        }
    }
    for part in name.split('/') {
        if part.is_empty()
            || part.starts_with('.')
            || part.ends_with('.')
            || part.ends_with(".lock")
        {
            return invalid("contains an invalid path component");
        }
    }
    Ok(name.to_string())
}

fn run_git(git_dir: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .output()
        .with_context(|| format!("run git {:?}", args))?;
    if !output.status.success() {
        bail!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PublishAuthority;
    use base64::Engine as _;
    use jj_lib::settings::UserSettings;
    use jj_tandem_protocol::forge::{FileChange, FileChangeAction, LandRequest, SnapshotRequest};
    use std::os::unix::fs::PermissionsExt as _;

    fn test_settings() -> UserSettings {
        let mut config = jj_lib::config::StackedConfig::with_defaults();
        let mut layer = jj_lib::config::ConfigLayer::empty(jj_lib::config::ConfigSource::User);
        layer.set_value("user.name", "Bundle Test").unwrap();
        layer
            .set_value("user.email", "bundle-test@example.com")
            .unwrap();
        config.add_layer(layer);
        UserSettings::from_config_and_home_dir(config, None).expect("settings")
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed in {}: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn unpack_bundle(bundle: &[u8], dest: &Path) -> Vec<String> {
        let temp = tempfile::TempDir::new().unwrap();
        let bundle_path = temp.path().join("repo.bundle");
        fs::write(&bundle_path, bundle).unwrap();
        fs::create_dir_all(dest).unwrap();
        git_in(dest, &["init", "--quiet"]);
        git_in(
            dest,
            &[
                "fetch",
                "--quiet",
                "--update-head-ok",
                bundle_path.to_str().unwrap(),
                "+refs/heads/*:refs/heads/*",
            ],
        );
        let listed = git_in(
            dest,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        );
        listed
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn git_bundle_import_compaction_cold_recovery_and_export_round_trip() {
        let root = tempfile::TempDir::new().unwrap();
        let source = root.path().join("source");
        fs::create_dir_all(source.join("nested")).unwrap();
        git_in(&source, &["init", "--quiet", "-b", "main"]);
        git_in(&source, &["config", "user.name", "Bundle Test"]);
        git_in(&source, &["config", "user.email", "bundle@example.com"]);
        git_in(&source, &["config", "commit.gpgsign", "false"]);

        let nested_bytes = b"nested file \x00\xff bytes\n".to_vec();
        let script_bytes = b"#!/bin/sh\necho ok\n".to_vec();
        fs::write(source.join("nested/data.bin"), &nested_bytes).unwrap();
        let script_path = source.join("run.sh");
        fs::write(&script_path, &script_bytes).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();
        std::os::unix::fs::symlink("nested/data.bin", source.join("link.bin")).unwrap();

        git_in(&source, &["add", "--all"]);
        git_in(&source, &["commit", "--quiet", "-m", "base commit"]);
        let feature_sha = git_in(&source, &["rev-parse", "HEAD"]);
        git_in(&source, &["branch", "feature"]);

        let second_bytes = b"second commit on main\n".to_vec();
        fs::write(source.join("second.txt"), &second_bytes).unwrap();
        git_in(&source, &["add", "--all"]);
        git_in(&source, &["commit", "--quiet", "-m", "second commit"]);
        let initial_main_sha = git_in(&source, &["rev-parse", "HEAD"]);

        let bundle_path = root.path().join("source.bundle");
        git_in(
            &source,
            &[
                "bundle",
                "create",
                bundle_path.to_str().unwrap(),
                "--branches",
            ],
        );
        let bundle_bytes = fs::read(&bundle_path).unwrap();

        let bucket_dir = root.path().join("bucket");
        fs::create_dir_all(&bucket_dir).unwrap();
        let bucket_spec = bucket_dir.to_string_lossy().into_owned();
        let settings = test_settings();

        let (repo, summary) = Repository::import_git_bundle(
            &settings,
            root.path().join("server-cache"),
            Some(&bucket_spec),
            &bundle_bytes,
            Some("main"),
        )
        .expect("import git bundle");
        assert!(summary.imported_bookmarks.contains(&"main".to_string()));
        assert!(summary.imported_bookmarks.contains(&"feature".to_string()));
        assert_eq!(
            summary.head_commit_id.as_deref(),
            Some(initial_main_sha.as_str())
        );

        let landed_bytes = b"landed via tandem\n".to_vec();
        let snap = repo
            .snapshot_workspace_sync(
                "agent-a",
                &SnapshotRequest {
                    expected_version: None,
                    base_rev: Some("main".to_string()),
                    description: Some("tandem change".to_string()),
                    changes: vec![FileChange {
                        path: "tandem.txt".to_string(),
                        action: FileChangeAction::Upsert,
                        content_base64: Some(
                            base64::engine::general_purpose::STANDARD.encode(&landed_bytes),
                        ),
                        file_id: None,
                        executable: Some(false),
                        symlink_target: None,
                    }],
                    sparse_paths: None,
                },
                &PublishAuthority::Admin,
            )
            .expect("snapshot workspace");
        let landed = repo
            .land_sync(
                LandRequest {
                    source: snap.commit_id.clone(),
                    target_bookmark: Some("main".to_string()),
                    allow_conflicts: Some(false),
                    message: None,
                },
                &PublishAuthority::Admin,
            )
            .expect("land onto main");
        let landed_main_sha = landed.landed_commit_id;

        repo.compact_sync(true).expect("compact and gc");
        drop(repo);

        let cold = Repository::new(
            &settings,
            root.path().join("cold-cache"),
            Some(&bucket_spec),
        )
        .expect("cold recover");
        let exported = cold
            .export_git_bundle_sync(None, None)
            .expect("export git bundle from cold cache");

        let unpacked = root.path().join("unpacked");
        let branches = unpack_bundle(&exported, &unpacked);
        assert_eq!(branches, vec!["feature".to_string(), "main".to_string()]);
        assert_eq!(git_in(&unpacked, &["rev-parse", "feature"]), feature_sha);
        assert_eq!(git_in(&unpacked, &["rev-parse", "main"]), landed_main_sha);

        git_in(&unpacked, &["checkout", "--quiet", "main"]);
        assert_eq!(
            fs::read(unpacked.join("nested/data.bin")).unwrap(),
            nested_bytes
        );
        assert_eq!(fs::read(unpacked.join("second.txt")).unwrap(), second_bytes);
        assert_eq!(fs::read(unpacked.join("tandem.txt")).unwrap(), landed_bytes);
        assert_eq!(fs::read(unpacked.join("run.sh")).unwrap(), script_bytes);
        assert_eq!(
            fs::symlink_metadata(unpacked.join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0o111,
            "executable bit preserved"
        );
        assert_eq!(
            fs::read_link(unpacked.join("link.bin")).unwrap(),
            Path::new("nested/data.bin")
        );
    }

    #[test]
    fn git_bundle_export_single_workspace_shard_rev() {
        let root = tempfile::TempDir::new().unwrap();
        let bucket_dir = root.path().join("bucket");
        fs::create_dir_all(&bucket_dir).unwrap();
        let bucket_spec = bucket_dir.to_string_lossy().into_owned();
        let settings = test_settings();
        let repo =
            Repository::new(&settings, root.path().join("cache"), Some(&bucket_spec)).unwrap();
        repo.durably_initialize().unwrap();

        let shard_bytes = b"unlanded shard bytes\n".to_vec();
        repo.snapshot_workspace_sync(
            "agent-a",
            &SnapshotRequest {
                expected_version: None,
                base_rev: None,
                description: Some("wip".to_string()),
                changes: vec![FileChange {
                    path: "wip.txt".to_string(),
                    action: FileChangeAction::Upsert,
                    content_base64: Some(
                        base64::engine::general_purpose::STANDARD.encode(&shard_bytes),
                    ),
                    file_id: None,
                    executable: Some(false),
                    symlink_target: None,
                }],
                sparse_paths: None,
            },
            &PublishAuthority::Admin,
        )
        .unwrap();

        let exported = repo
            .export_git_bundle_sync(Some("workspace:agent-a"), Some("agent-branch"))
            .expect("export workspace shard");
        let unpacked = root.path().join("unpacked");
        let branches = unpack_bundle(&exported, &unpacked);
        assert_eq!(branches, vec!["agent-branch".to_string()]);
        git_in(&unpacked, &["checkout", "--quiet", "agent-branch"]);
        assert_eq!(fs::read(unpacked.join("wip.txt")).unwrap(), shard_bytes);
    }

    #[test]
    fn git_bundle_rejects_corrupt_bundle_and_empty_repo_export() {
        let root = tempfile::TempDir::new().unwrap();
        let bucket_dir = root.path().join("bucket");
        fs::create_dir_all(&bucket_dir).unwrap();
        let bucket_spec = bucket_dir.to_string_lossy().into_owned();
        let settings = test_settings();

        let err = Repository::import_git_bundle(
            &settings,
            root.path().join("import-empty"),
            Some(&bucket_spec),
            b"",
            None,
        )
        .err()
        .expect("empty bundle rejected");
        assert!(err.downcast_ref::<InvalidRequest>().is_some());

        let err = Repository::import_git_bundle(
            &settings,
            root.path().join("import-corrupt"),
            Some(&bucket_spec),
            b"not a git bundle at all",
            None,
        )
        .err()
        .expect("corrupt bundle rejected");
        assert!(err.downcast_ref::<InvalidRequest>().is_some());

        let repo =
            Repository::new(&settings, root.path().join("empty"), Some(&bucket_spec)).unwrap();
        repo.durably_initialize().unwrap();
        let err = repo
            .export_git_bundle_sync(Some("root()"), None)
            .expect_err("root commit export rejected");
        assert!(err.downcast_ref::<InvalidRequest>().is_some());
    }
}
