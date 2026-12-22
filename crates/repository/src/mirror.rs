//! Durable GitHub push mirror configuration and sync status stored in the bucket.
//!
//! Mirror settings live at `mirror/github.json` and the last push status lives
//! at `mirror/status.json`. Changing the target `owner` or `repo` clears stale
//! sync status so `pushed_refs` from a previous target never suppress pushes to
//! the new destination.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_tandem_protocol::forge::{
    validate_github_owner, validate_github_repo, GitHubMirrorConfig, MirrorSyncStatus,
    SetGitHubMirrorRequest,
};
use jj_tandem_protocol::hex::from_hex;
use jj_tandem_storage::CasError;

use crate::git_bundle::validate_git_branch_name;
use crate::{InvalidRequest, Repository};

const MIRROR_CONFIG_KEY: &str = "mirror/github.json";
const MIRROR_STATUS_KEY: &str = "mirror/status.json";
const MAX_CAS_ATTEMPTS: usize = 16;

fn invalid_request(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(InvalidRequest(message.into()))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn decode_config(bytes: &[u8]) -> Result<GitHubMirrorConfig> {
    serde_json::from_slice(bytes)
        .with_context(|| format!("decode mirror config {MIRROR_CONFIG_KEY}"))
}

fn decode_status(bytes: &[u8]) -> Result<MirrorSyncStatus> {
    serde_json::from_slice(bytes)
        .with_context(|| format!("decode mirror status {MIRROR_STATUS_KEY}"))
}

fn normalize_bookmarks(bookmarks: Option<Vec<String>>) -> Result<Vec<String>> {
    let raw = match bookmarks {
        Some(list) if !list.is_empty() => list,
        _ => return Ok(vec!["main".to_string()]),
    };
    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(raw.len());
    for item in raw {
        let trimmed = item.trim();
        let valid = if trimmed == "*" {
            "*".to_string()
        } else {
            validate_git_branch_name(trimmed)?
        };
        if seen.insert(valid.clone()) {
            normalized.push(valid);
        }
    }
    Ok(normalized)
}

impl Repository {
    /// Load the configured GitHub mirror settings from the bucket, if any.
    pub fn get_github_mirror_config_sync(&self) -> Result<Option<GitHubMirrorConfig>> {
        match self
            .bucket
            .get(MIRROR_CONFIG_KEY)
            .with_context(|| format!("read mirror config {MIRROR_CONFIG_KEY}"))?
        {
            Some(bytes) => Ok(Some(decode_config(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Validate and durably persist GitHub mirror configuration.
    ///
    /// Preserves the existing `enabled` flag when `req.enabled` is `None` (and
    /// defaults to `true` for a new config). Clears `mirror/status.json` if
    /// `owner` or `repo` changed relative to the previous configuration.
    pub fn set_github_mirror_config_sync(
        &self,
        req: SetGitHubMirrorRequest,
    ) -> Result<GitHubMirrorConfig> {
        validate_github_owner(&req.owner).map_err(invalid_request)?;
        validate_github_repo(&req.repo).map_err(invalid_request)?;
        let bookmarks = normalize_bookmarks(req.bookmarks)?;
        let updated_at = now_unix_secs();

        let (config, target_changed) = if self.bucket_conditional_put {
            let mut result = None;
            for attempt in 1..=MAX_CAS_ATTEMPTS {
                let (existing, expected_etag) = match self
                    .bucket
                    .get_with_etag(MIRROR_CONFIG_KEY)
                    .with_context(|| {
                    format!("read mirror config {MIRROR_CONFIG_KEY}")
                })? {
                    Some((bytes, etag)) => (Some(decode_config(&bytes)?), Some(etag)),
                    None => (None, None),
                };
                let enabled = req
                    .enabled
                    .unwrap_or_else(|| existing.as_ref().is_none_or(|cfg| cfg.enabled));
                let target_changed = existing
                    .as_ref()
                    .is_some_and(|prev| prev.owner != req.owner || prev.repo != req.repo);
                let config = GitHubMirrorConfig {
                    owner: req.owner.clone(),
                    repo: req.repo.clone(),
                    installation_id: req.installation_id,
                    bookmarks: bookmarks.clone(),
                    force: req.force,
                    enabled,
                    updated_at,
                };
                let data = serde_json::to_vec_pretty(&config).context("encode mirror config")?;
                match self.bucket.compare_and_put(
                    MIRROR_CONFIG_KEY,
                    &data,
                    expected_etag.as_deref(),
                ) {
                    Ok(_) => {
                        result = Some((config, target_changed));
                        break;
                    }
                    Err(CasError::Conflict) => {
                        if attempt == MAX_CAS_ATTEMPTS {
                            break;
                        }
                    }
                    Err(CasError::Other(err)) => {
                        return Err(err.context(format!("write mirror config {MIRROR_CONFIG_KEY}")));
                    }
                }
            }
            match result {
                Some(pair) => pair,
                None => bail!(
                    "write mirror config {MIRROR_CONFIG_KEY}: lost {MAX_CAS_ATTEMPTS} conditional-put races"
                ),
            }
        } else {
            let _guard = self
                .mirror_lock
                .lock()
                .map_err(|err| anyhow!("mirror lock: {err}"))?;
            let existing = match self
                .bucket
                .get(MIRROR_CONFIG_KEY)
                .with_context(|| format!("read mirror config {MIRROR_CONFIG_KEY}"))?
            {
                Some(bytes) => Some(decode_config(&bytes)?),
                None => None,
            };
            let enabled = req
                .enabled
                .unwrap_or_else(|| existing.as_ref().is_none_or(|cfg| cfg.enabled));
            let target_changed = existing
                .as_ref()
                .is_some_and(|prev| prev.owner != req.owner || prev.repo != req.repo);
            let config = GitHubMirrorConfig {
                owner: req.owner,
                repo: req.repo,
                installation_id: req.installation_id,
                bookmarks,
                force: req.force,
                enabled,
                updated_at,
            };
            let data = serde_json::to_vec_pretty(&config).context("encode mirror config")?;
            self.bucket
                .put_overwrite(MIRROR_CONFIG_KEY, &data)
                .with_context(|| format!("write mirror config {MIRROR_CONFIG_KEY}"))?;
            if target_changed {
                self.bucket
                    .delete(MIRROR_STATUS_KEY)
                    .with_context(|| format!("delete stale mirror status {MIRROR_STATUS_KEY}"))?;
            }
            return Ok(config);
        };

        if target_changed {
            self.bucket
                .delete(MIRROR_STATUS_KEY)
                .with_context(|| format!("delete stale mirror status {MIRROR_STATUS_KEY}"))?;
        }
        Ok(config)
    }

    /// Delete GitHub mirror configuration and status from the bucket.
    ///
    /// Returns `true` when a configuration object existed before deletion.
    pub fn delete_github_mirror_config_sync(&self) -> Result<bool> {
        let _guard = if self.bucket_conditional_put {
            None
        } else {
            Some(
                self.mirror_lock
                    .lock()
                    .map_err(|err| anyhow!("mirror lock: {err}"))?,
            )
        };
        let existed = self
            .bucket
            .get_with_etag(MIRROR_CONFIG_KEY)
            .with_context(|| format!("read mirror config {MIRROR_CONFIG_KEY}"))?
            .is_some();
        if existed {
            self.bucket
                .delete(MIRROR_CONFIG_KEY)
                .with_context(|| format!("delete mirror config {MIRROR_CONFIG_KEY}"))?;
        }
        self.bucket
            .delete(MIRROR_STATUS_KEY)
            .with_context(|| format!("delete mirror status {MIRROR_STATUS_KEY}"))?;
        Ok(existed)
    }

    /// Load the last recorded GitHub mirror sync status from the bucket, if any.
    pub fn get_github_mirror_status_sync(&self) -> Result<Option<MirrorSyncStatus>> {
        match self
            .bucket
            .get(MIRROR_STATUS_KEY)
            .with_context(|| format!("read mirror status {MIRROR_STATUS_KEY}"))?
        {
            Some(bytes) => Ok(Some(decode_status(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Durably record GitHub mirror sync status in the bucket.
    pub fn record_github_mirror_status_sync(&self, status: &MirrorSyncStatus) -> Result<()> {
        let data = serde_json::to_vec_pretty(status).context("encode mirror status")?;
        if self.bucket_conditional_put {
            let mut written = false;
            for attempt in 1..=MAX_CAS_ATTEMPTS {
                let expected_etag = self
                    .bucket
                    .get_with_etag(MIRROR_STATUS_KEY)
                    .with_context(|| format!("read mirror status {MIRROR_STATUS_KEY}"))?
                    .map(|(_, etag)| etag);
                match self.bucket.compare_and_put(
                    MIRROR_STATUS_KEY,
                    &data,
                    expected_etag.as_deref(),
                ) {
                    Ok(_) => {
                        written = true;
                        break;
                    }
                    Err(CasError::Conflict) => {
                        if attempt == MAX_CAS_ATTEMPTS {
                            break;
                        }
                    }
                    Err(CasError::Other(err)) => {
                        return Err(err.context(format!("write mirror status {MIRROR_STATUS_KEY}")));
                    }
                }
            }
            if !written {
                bail!(
                    "write mirror status {MIRROR_STATUS_KEY}: lost {MAX_CAS_ATTEMPTS} conditional-put races"
                );
            }
        } else {
            let _guard = self
                .mirror_lock
                .lock()
                .map_err(|err| anyhow!("mirror lock: {err}"))?;
            self.bucket
                .put_overwrite(MIRROR_STATUS_KEY, &data)
                .with_context(|| format!("write mirror status {MIRROR_STATUS_KEY}"))?;
        }
        Ok(())
    }

    /// Resolve configured mirror bookmarks against the current head view.
    ///
    /// A `"*"` entry selects all normal non-root local bookmarks; otherwise only
    /// explicitly listed normal non-root local bookmarks are returned, and
    /// missing bookmarks are silently omitted.
    pub fn resolve_mirror_bookmarks_sync(
        &self,
        bookmarks: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let loaded = pollster::block_on(self.repo_loader.load_at_head(None))
            .map_err(|e| anyhow!("load repository at head for mirror: {e}"))?;
        let root_commit_id = self.store.root_commit_id().clone();
        let match_all = bookmarks.iter().any(|b| b == "*");
        let wanted: HashSet<&str> = bookmarks.iter().map(String::as_str).collect();
        let mut resolved = BTreeMap::new();
        for (name, target) in loaded.view().local_bookmarks() {
            let Some(id) = target.as_normal() else {
                continue;
            };
            if id == &root_commit_id {
                continue;
            }
            let name_str = name.as_str();
            if match_all || wanted.contains(name_str) {
                resolved.insert(name_str.to_string(), id.hex());
            }
        }
        Ok(resolved)
    }

    /// Materialize the resolved bookmark-to-commit map into a temporary Git repo.
    pub fn materialize_mirror_git_repo_sync(
        &self,
        refs: &BTreeMap<String, String>,
    ) -> Result<(tempfile::TempDir, PathBuf)> {
        if refs.is_empty() {
            return Err(invalid_request("no mirror bookmarks to materialize"));
        }
        let expected_len = self.store.backend().commit_id_length();
        let mut target_refs = Vec::with_capacity(refs.len());
        for (bookmark, hex) in refs {
            let branch = validate_git_branch_name(bookmark)?;
            let bytes = from_hex(hex).map_err(|err| {
                invalid_request(format!("mirror commit id `{hex}` is not valid hex: {err}"))
            })?;
            if bytes.len() != expected_len {
                return Err(invalid_request(format!(
                    "mirror commit id `{hex}` has invalid length {} (expected {expected_len})",
                    bytes.len()
                )));
            }
            target_refs.push((format!("refs/heads/{branch}"), CommitId::new(bytes)));
        }
        self.materialize_git_refs_to_temp_repo(&target_refs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PublishAuthority;
    use base64::Engine as _;
    use jj_lib::settings::UserSettings;
    use jj_tandem_protocol::forge::{
        FileChange, FileChangeAction, MirrorSyncState, SnapshotRequest,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::process::Command;

    fn test_settings() -> UserSettings {
        let mut config = jj_lib::config::StackedConfig::with_defaults();
        let mut layer = jj_lib::config::ConfigLayer::empty(jj_lib::config::ConfigSource::User);
        layer.set_value("user.name", "Mirror Test").unwrap();
        layer
            .set_value("user.email", "mirror-test@example.com")
            .unwrap();
        config.add_layer(layer);
        UserSettings::from_config_and_home_dir(config, None).expect("settings")
    }

    fn new_bucket(root: &Path) -> String {
        let bucket = root.join("bucket");
        fs::create_dir_all(&bucket).unwrap();
        bucket.to_string_lossy().into_owned()
    }

    fn git_bytes(git_dir: &Path, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(git_dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn git_text(git_dir: &Path, args: &[&str]) -> String {
        String::from_utf8(git_bytes(git_dir, args))
            .expect("utf-8 git output")
            .trim()
            .to_string()
    }

    fn snapshot_files(
        repo: &Repository,
        workspace: &str,
        base_rev: Option<&str>,
        changes: Vec<FileChange>,
    ) -> String {
        repo.snapshot_workspace_sync(
            workspace,
            &SnapshotRequest {
                expected_version: None,
                base_rev: base_rev.map(str::to_string),
                description: Some(format!("commit on {workspace}")),
                sparse_paths: None,
                changes,
            },
            &PublishAuthority::Admin,
        )
        .expect("snapshot workspace")
        .commit_id
    }

    #[test]
    fn mirror_config_crud_validation_and_cold_recovery() {
        let root = tempfile::TempDir::new().unwrap();
        let bucket_spec = new_bucket(root.path());
        let settings = test_settings();
        let repo =
            Repository::new(&settings, root.path().join("cache-one"), Some(&bucket_spec)).unwrap();
        repo.durably_initialize().unwrap();

        assert!(repo.get_github_mirror_config_sync().unwrap().is_none());
        assert!(repo.get_github_mirror_status_sync().unwrap().is_none());
        assert!(!repo.delete_github_mirror_config_sync().unwrap());

        let created = repo
            .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                owner: "octocat".to_string(),
                repo: "hello-world".to_string(),
                installation_id: Some(42),
                bookmarks: None,
                force: false,
                enabled: None,
            })
            .expect("create mirror config");
        assert_eq!(created.owner, "octocat");
        assert_eq!(created.repo, "hello-world");
        assert_eq!(created.installation_id, Some(42));
        assert_eq!(created.bookmarks, vec!["main".to_string()]);
        assert!(!created.force);
        assert!(created.enabled);
        assert!(created.updated_at > 0);
        assert_eq!(
            repo.get_github_mirror_config_sync().unwrap(),
            Some(created.clone())
        );

        let updated = repo
            .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                owner: "octocat".to_string(),
                repo: "hello-world".to_string(),
                installation_id: None,
                bookmarks: Some(vec![
                    " feature ".to_string(),
                    "main".to_string(),
                    "feature".to_string(),
                ]),
                force: true,
                enabled: None,
            })
            .expect("update mirror config");
        assert_eq!(
            updated.bookmarks,
            vec!["feature".to_string(), "main".to_string()]
        );
        assert!(updated.force);
        assert!(updated.enabled, "enabled preserved when omitted");
        assert_eq!(updated.installation_id, None);

        let disabled = repo
            .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                owner: "octocat".to_string(),
                repo: "hello-world".to_string(),
                installation_id: None,
                bookmarks: Some(vec![]),
                force: false,
                enabled: Some(false),
            })
            .expect("disable mirror config");
        assert!(!disabled.enabled);
        assert_eq!(disabled.bookmarks, vec!["main".to_string()]);

        let wildcard = repo
            .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                owner: "octocat".to_string(),
                repo: "hello-world".to_string(),
                installation_id: Some(7),
                bookmarks: Some(vec![" * ".to_string()]),
                force: false,
                enabled: None,
            })
            .expect("wildcard mirror config");
        assert!(!wildcard.enabled, "disabled flag preserved when omitted");
        assert_eq!(wildcard.bookmarks, vec!["*".to_string()]);

        for bad_owner in ["", "-bad", "bad-", "a--b", "bad/owner", "bad owner"] {
            let err = repo
                .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                    owner: bad_owner.to_string(),
                    repo: "hello".to_string(),
                    installation_id: None,
                    bookmarks: None,
                    force: false,
                    enabled: None,
                })
                .expect_err("invalid owner must fail");
            assert!(
                err.downcast_ref::<InvalidRequest>().is_some(),
                "expected InvalidRequest for owner {bad_owner:?}, got {err:#}"
            );
        }
        for bad_repo in ["", ".", "..", "hello.git", "bad/repo", "bad repo"] {
            let err = repo
                .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                    owner: "octocat".to_string(),
                    repo: bad_repo.to_string(),
                    installation_id: None,
                    bookmarks: None,
                    force: false,
                    enabled: None,
                })
                .expect_err("invalid repo must fail");
            assert!(
                err.downcast_ref::<InvalidRequest>().is_some(),
                "expected InvalidRequest for repo {bad_repo:?}, got {err:#}"
            );
        }
        for bad_bookmark in ["", "   ", "a..b", "refs.lock", "bad name", "/main", "main/"] {
            let err = repo
                .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                    owner: "octocat".to_string(),
                    repo: "hello".to_string(),
                    installation_id: None,
                    bookmarks: Some(vec![bad_bookmark.to_string()]),
                    force: false,
                    enabled: None,
                })
                .expect_err("invalid bookmark must fail");
            assert!(
                err.downcast_ref::<InvalidRequest>().is_some(),
                "expected InvalidRequest for bookmark {bad_bookmark:?}, got {err:#}"
            );
        }

        let status = MirrorSyncStatus {
            state: MirrorSyncState::Synced,
            last_attempt_at: Some(100),
            last_success_at: Some(101),
            last_error: None,
            pushed_refs: BTreeMap::from([("main".to_string(), "deadbeef".to_string())]),
        };
        repo.record_github_mirror_status_sync(&status).unwrap();
        drop(repo);

        let cold =
            Repository::new(&settings, root.path().join("cache-two"), Some(&bucket_spec)).unwrap();
        assert_eq!(
            cold.get_github_mirror_config_sync().unwrap(),
            Some(wildcard)
        );
        assert_eq!(cold.get_github_mirror_status_sync().unwrap(), Some(status));

        assert!(cold.delete_github_mirror_config_sync().unwrap());
        assert!(cold.get_github_mirror_config_sync().unwrap().is_none());
        assert!(cold.get_github_mirror_status_sync().unwrap().is_none());
        assert!(!cold.delete_github_mirror_config_sync().unwrap());
    }

    #[test]
    fn changing_mirror_target_clears_stale_status() {
        let root = tempfile::TempDir::new().unwrap();
        let bucket_spec = new_bucket(root.path());
        let settings = test_settings();
        let repo =
            Repository::new(&settings, root.path().join("cache-one"), Some(&bucket_spec)).unwrap();
        repo.durably_initialize().unwrap();

        repo.set_github_mirror_config_sync(SetGitHubMirrorRequest {
            owner: "octocat".to_string(),
            repo: "alpha".to_string(),
            installation_id: Some(1),
            bookmarks: Some(vec!["main".to_string()]),
            force: false,
            enabled: Some(true),
        })
        .unwrap();

        let status = MirrorSyncStatus {
            state: MirrorSyncState::Synced,
            last_attempt_at: Some(10),
            last_success_at: Some(11),
            last_error: None,
            pushed_refs: BTreeMap::from([("main".to_string(), "0123456789abcdef".to_string())]),
        };
        repo.record_github_mirror_status_sync(&status).unwrap();

        // Updating non-target fields preserves status.
        repo.set_github_mirror_config_sync(SetGitHubMirrorRequest {
            owner: "octocat".to_string(),
            repo: "alpha".to_string(),
            installation_id: Some(2),
            bookmarks: Some(vec!["*".to_string()]),
            force: true,
            enabled: None,
        })
        .unwrap();
        assert_eq!(
            repo.get_github_mirror_status_sync().unwrap(),
            Some(status.clone())
        );

        // Changing repo clears status.
        repo.set_github_mirror_config_sync(SetGitHubMirrorRequest {
            owner: "octocat".to_string(),
            repo: "beta".to_string(),
            installation_id: Some(2),
            bookmarks: Some(vec!["*".to_string()]),
            force: false,
            enabled: None,
        })
        .unwrap();
        assert!(repo.get_github_mirror_status_sync().unwrap().is_none());

        // Changing owner also clears status, including across cold recovery.
        repo.record_github_mirror_status_sync(&status).unwrap();
        repo.set_github_mirror_config_sync(SetGitHubMirrorRequest {
            owner: "hubot".to_string(),
            repo: "beta".to_string(),
            installation_id: Some(3),
            bookmarks: Some(vec!["main".to_string()]),
            force: false,
            enabled: None,
        })
        .unwrap();
        assert!(repo.get_github_mirror_status_sync().unwrap().is_none());
        drop(repo);

        let cold =
            Repository::new(&settings, root.path().join("cache-two"), Some(&bucket_spec)).unwrap();
        assert!(cold.get_github_mirror_status_sync().unwrap().is_none());
    }

    #[test]
    fn resolve_mirror_bookmarks_handles_explicit_wildcard_missing_and_empty_repo() {
        let root = tempfile::TempDir::new().unwrap();
        let bucket_spec = new_bucket(root.path());
        let settings = test_settings();
        let repo =
            Repository::new(&settings, root.path().join("cache"), Some(&bucket_spec)).unwrap();
        repo.durably_initialize().unwrap();

        assert!(repo
            .resolve_mirror_bookmarks_sync(&["main".to_string()])
            .unwrap()
            .is_empty());
        assert!(repo
            .resolve_mirror_bookmarks_sync(&["*".to_string()])
            .unwrap()
            .is_empty());

        let main_id = snapshot_files(
            &repo,
            "ws-main",
            None,
            vec![FileChange {
                path: "main.txt".to_string(),
                action: FileChangeAction::Upsert,
                content_base64: Some(base64::engine::general_purpose::STANDARD.encode(b"main\n")),
                file_id: None,
                executable: Some(false),
                symlink_target: None,
            }],
        );
        let release_id = snapshot_files(
            &repo,
            "ws-rel",
            Some(&main_id),
            vec![FileChange {
                path: "release.txt".to_string(),
                action: FileChangeAction::Upsert,
                content_base64: Some(
                    base64::engine::general_purpose::STANDARD.encode(b"release\n"),
                ),
                file_id: None,
                executable: Some(false),
                symlink_target: None,
            }],
        );
        let dev_id = snapshot_files(
            &repo,
            "ws-dev",
            Some(&main_id),
            vec![FileChange {
                path: "dev.txt".to_string(),
                action: FileChangeAction::Upsert,
                content_base64: Some(base64::engine::general_purpose::STANDARD.encode(b"dev\n")),
                file_id: None,
                executable: Some(false),
                symlink_target: None,
            }],
        );

        for (bookmark, rev) in [
            ("main", &main_id),
            ("release/v1", &release_id),
            ("dev", &dev_id),
        ] {
            repo.set_bookmark_sync(bookmark, rev, &PublishAuthority::Admin)
                .unwrap();
        }

        assert_eq!(
            repo.resolve_mirror_bookmarks_sync(&["main".to_string()])
                .unwrap(),
            BTreeMap::from([("main".to_string(), main_id.clone())])
        );
        assert_eq!(
            repo.resolve_mirror_bookmarks_sync(&[
                "main".to_string(),
                "release/v1".to_string(),
                "nonexistent".to_string(),
            ])
            .unwrap(),
            BTreeMap::from([
                ("main".to_string(), main_id.clone()),
                ("release/v1".to_string(), release_id.clone()),
            ])
        );
        assert_eq!(
            repo.resolve_mirror_bookmarks_sync(&["*".to_string()])
                .unwrap(),
            BTreeMap::from([
                ("dev".to_string(), dev_id),
                ("main".to_string(), main_id),
                ("release/v1".to_string(), release_id),
            ])
        );
        assert!(repo
            .resolve_mirror_bookmarks_sync(&["missing".to_string()])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn materialize_mirror_git_repo_after_compaction_and_cold_recovery() {
        let root = tempfile::TempDir::new().unwrap();
        let bucket_spec = new_bucket(root.path());
        let settings = test_settings();
        let repo =
            Repository::new(&settings, root.path().join("cache-one"), Some(&bucket_spec)).unwrap();
        repo.durably_initialize().unwrap();

        let err = repo
            .materialize_mirror_git_repo_sync(&BTreeMap::new())
            .expect_err("empty refs rejected");
        assert!(err.downcast_ref::<InvalidRequest>().is_some());

        let binary_bytes = b"binary \x00\x01\xff bytes\n".to_vec();
        let script_bytes = b"#!/bin/sh\necho mirror\n".to_vec();
        let main_id = snapshot_files(
            &repo,
            "ws-main",
            None,
            vec![
                FileChange {
                    path: "nested/data.bin".to_string(),
                    action: FileChangeAction::Upsert,
                    content_base64: Some(
                        base64::engine::general_purpose::STANDARD.encode(&binary_bytes),
                    ),
                    file_id: None,
                    executable: Some(false),
                    symlink_target: None,
                },
                FileChange {
                    path: "run.sh".to_string(),
                    action: FileChangeAction::Upsert,
                    content_base64: Some(
                        base64::engine::general_purpose::STANDARD.encode(&script_bytes),
                    ),
                    file_id: None,
                    executable: Some(true),
                    symlink_target: None,
                },
                FileChange {
                    path: "link.bin".to_string(),
                    action: FileChangeAction::Symlink,
                    content_base64: None,
                    file_id: None,
                    executable: None,
                    symlink_target: Some("nested/data.bin".to_string()),
                },
            ],
        );
        let feature_bytes = b"feature branch bytes\n".to_vec();
        let feature_id = snapshot_files(
            &repo,
            "ws-feature",
            Some(&main_id),
            vec![FileChange {
                path: "feature.txt".to_string(),
                action: FileChangeAction::Upsert,
                content_base64: Some(
                    base64::engine::general_purpose::STANDARD.encode(&feature_bytes),
                ),
                file_id: None,
                executable: Some(false),
                symlink_target: None,
            }],
        );
        repo.set_bookmark_sync("main", &main_id, &PublishAuthority::Admin)
            .unwrap();
        repo.set_bookmark_sync("feature", &feature_id, &PublishAuthority::Admin)
            .unwrap();

        repo.compact_sync(true).expect("compact and gc");
        drop(repo);

        let cold =
            Repository::new(&settings, root.path().join("cache-two"), Some(&bucket_spec)).unwrap();
        let resolved = cold
            .resolve_mirror_bookmarks_sync(&["*".to_string()])
            .expect("resolve bookmarks");
        assert_eq!(
            resolved,
            BTreeMap::from([
                ("feature".to_string(), feature_id.clone()),
                ("main".to_string(), main_id.clone()),
            ])
        );

        let err = cold
            .materialize_mirror_git_repo_sync(&BTreeMap::from([(
                "main".to_string(),
                "not-hex".to_string(),
            )]))
            .expect_err("invalid hex rejected");
        assert!(err.downcast_ref::<InvalidRequest>().is_some());

        let (_temp, git_dir) = cold
            .materialize_mirror_git_repo_sync(&resolved)
            .expect("materialize mirror git repo");
        assert_eq!(
            git_text(&git_dir, &["rev-parse", "refs/heads/main"]),
            main_id
        );
        assert_eq!(
            git_text(&git_dir, &["rev-parse", "refs/heads/feature"]),
            feature_id
        );
        assert_eq!(
            git_text(&git_dir, &["symbolic-ref", "HEAD"]),
            "refs/heads/main"
        );
        assert_eq!(
            git_bytes(&git_dir, &["show", "refs/heads/main:nested/data.bin"]),
            binary_bytes
        );
        assert_eq!(
            git_bytes(&git_dir, &["show", "refs/heads/feature:feature.txt"]),
            feature_bytes
        );

        let checkout = root.path().join("checkout");
        let output = Command::new("git")
            .args([
                "clone",
                "--quiet",
                "--branch",
                "main",
                git_dir.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ])
            .output()
            .expect("clone materialized repo");
        assert!(
            output.status.success(),
            "git clone failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(checkout.join("nested/data.bin")).unwrap(),
            binary_bytes
        );
        assert_eq!(fs::read(checkout.join("run.sh")).unwrap(), script_bytes);
        assert_eq!(
            fs::symlink_metadata(checkout.join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0o111
        );
        assert_eq!(
            fs::read_link(checkout.join("link.bin")).unwrap(),
            Path::new("nested/data.bin")
        );
    }
}
