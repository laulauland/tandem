//! Durable GitHub push mirror configuration and sync status stored in the bucket.
//!
//! `mirror/github.json` holds the settings and the status of the last push. It
//! is one object, so that a status can never be about another target than the
//! settings, and it is never deleted: a write that arrives late then always
//! meets a newer version and has no effect.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_tandem_protocol::forge::{
    validate_github_owner, validate_github_repo, GitHubMirrorConfig, MirrorSyncStatus,
    SetGitHubMirrorRequest,
};
use jj_tandem_protocol::hex::from_hex;
use jj_tandem_storage::CasError;
use serde::{Deserialize, Serialize};

use crate::git_bundle::validate_git_branch_name;
use crate::{InvalidRequest, Repository};

pub const MIRROR_KEY: &str = "mirror/github.json";
/// Where v0.5.0 keeps the status, beside an object with only the settings.
const OLD_STATUS_KEY: &str = "mirror/status.json";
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

/// What the bucket knows about the mirror. No mirror is an empty one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Mirror {
    pub config: Option<GitHubMirrorConfig>,
    pub status: Option<MirrorSyncStatus>,
    /// Grows with each write, so no two versions have the same bytes. Without
    /// it, a late write for the first of two equal versions would replace the
    /// second one.
    #[serde(default)]
    revision: u64,
}

impl Mirror {
    fn is_to(&self, other: &GitHubMirrorConfig) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| config.owner == other.owner && config.repo == other.repo)
    }
}

/// The two forms of [`MIRROR_KEY`].
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredMirror {
    Old(GitHubMirrorConfig),
    Current(Mirror),
}

fn decode_mirror(bytes: &[u8]) -> Result<StoredMirror> {
    serde_json::from_slice(bytes).with_context(|| format!("decode {MIRROR_KEY}"))
}

/// Whether the settings in this object ask for background pushes.
pub fn is_mirror_enabled(bytes: &[u8]) -> Result<bool> {
    let config = match decode_mirror(bytes)? {
        StoredMirror::Old(config) => Some(config),
        StoredMirror::Current(mirror) => mirror.config,
    };
    Ok(config.is_some_and(|config| config.enabled))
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
    fn read_mirror(&self) -> Result<(Mirror, Option<String>)> {
        let stored = self.bucket.get_with_etag(MIRROR_KEY);
        let Some((bytes, etag)) = stored.with_context(|| format!("read {MIRROR_KEY}"))? else {
            return Ok((Mirror::default(), None));
        };
        let mirror = match decode_mirror(&bytes)? {
            StoredMirror::Current(mirror) => mirror,
            StoredMirror::Old(config) => {
                let status = self.bucket.get(OLD_STATUS_KEY);
                let status = status.with_context(|| format!("read {OLD_STATUS_KEY}"))?;
                let status = status.map(|bytes| serde_json::from_slice(&bytes));
                Mirror {
                    config: Some(config),
                    status: status
                        .transpose()
                        .with_context(|| format!("decode {OLD_STATUS_KEY}"))?,
                    revision: 0,
                }
            }
        };
        Ok((mirror, Some(etag)))
    }

    /// Write what `edit` changes. It runs again if another write was first.
    fn update_mirror<T>(&self, mut edit: impl FnMut(&mut Mirror) -> T) -> Result<T> {
        for _ in 0..MAX_CAS_ATTEMPTS {
            let (before, etag) = self.read_mirror()?;
            let mut mirror = before.clone();
            let result = edit(&mut mirror);
            mirror.revision = before.revision;
            if mirror == before {
                return Ok(result);
            }
            mirror.revision += 1;
            let data = serde_json::to_vec_pretty(&mirror).context("encode the mirror")?;
            match self
                .bucket
                .compare_and_put(MIRROR_KEY, &data, etag.as_deref())
            {
                Ok(_) => return Ok(result),
                Err(CasError::Conflict) => {}
                Err(CasError::Other(error)) => {
                    return Err(error.context(format!("write {MIRROR_KEY}")))
                }
            }
        }
        bail!("write {MIRROR_KEY}: lost {MAX_CAS_ATTEMPTS} conditional-put races")
    }

    /// The settings and the status, both of one version.
    pub fn get_github_mirror_sync(&self) -> Result<Mirror> {
        Ok(self.read_mirror()?.0)
    }

    /// Validate and durably persist GitHub mirror configuration.
    ///
    /// Preserves the existing `enabled` flag when `req.enabled` is `None` (and
    /// defaults to `true` for a new config). A new target starts without a
    /// status: what was pushed to the old one says nothing about it.
    pub fn set_github_mirror_config_sync(&self, req: SetGitHubMirrorRequest) -> Result<Mirror> {
        validate_github_owner(&req.owner).map_err(invalid_request)?;
        validate_github_repo(&req.repo).map_err(invalid_request)?;
        let bookmarks = normalize_bookmarks(req.bookmarks)?;
        let updated_at = now_unix_secs();
        self.update_mirror(|mirror| {
            let enabled = mirror.config.as_ref().is_none_or(|config| config.enabled);
            let config = GitHubMirrorConfig {
                owner: req.owner.clone(),
                repo: req.repo.clone(),
                installation_id: req.installation_id,
                bookmarks: bookmarks.clone(),
                force: req.force,
                enabled: req.enabled.unwrap_or(enabled),
                updated_at,
            };
            if !mirror.is_to(&config) {
                mirror.status = None;
            }
            mirror.config = Some(config);
            mirror.clone()
        })
    }

    /// Remove the GitHub mirror configuration and status.
    ///
    /// Returns `true` when there was a configuration.
    pub fn delete_github_mirror_config_sync(&self) -> Result<bool> {
        self.update_mirror(|mirror| std::mem::take(mirror).config.is_some())
    }

    /// Durably record how the last push to the target of `config` ended. It has
    /// no effect if the mirror has another target now, or none.
    pub fn record_github_mirror_status_sync(
        &self,
        config: &GitHubMirrorConfig,
        status: &MirrorSyncStatus,
    ) -> Result<()> {
        self.update_mirror(|mirror| {
            if mirror.is_to(config) {
                mirror.status = Some(status.clone());
            }
        })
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
        let loaded = self.load_head_repo()?;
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
impl Repository {
    fn get_github_mirror_config_sync(&self) -> Result<Option<GitHubMirrorConfig>> {
        Ok(self.get_github_mirror_sync()?.config)
    }

    fn get_github_mirror_status_sync(&self) -> Result<Option<MirrorSyncStatus>> {
        Ok(self.get_github_mirror_sync()?.status)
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
            .expect("create mirror config")
            .config
            .unwrap();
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
            .expect("update mirror config")
            .config
            .unwrap();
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
            .expect("disable mirror config")
            .config
            .unwrap();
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
            .expect("wildcard mirror config")
            .config
            .unwrap();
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
        repo.record_github_mirror_status_sync(&wildcard, &status)
            .unwrap();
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
    fn a_late_enable_does_not_undo_a_second_delete() {
        let root = tempfile::TempDir::new().unwrap();
        let spec = new_bucket(root.path());
        let repo =
            Repository::new(&test_settings(), root.path().join("cache"), Some(&spec)).unwrap();
        let enable = |target: &str| {
            repo.set_github_mirror_config_sync(SetGitHubMirrorRequest {
                owner: "octocat".into(),
                repo: target.into(),
                installation_id: None,
                bookmarks: None,
                force: true,
                enabled: Some(true),
            })
            .unwrap()
        };
        let old = enable("old");
        assert!(repo.delete_github_mirror_config_sync().unwrap());
        // One request read the first empty mirror and stops before its write.
        let (_, expected) = repo.read_mirror().unwrap();
        enable("new");
        assert!(repo.delete_github_mirror_config_sync().unwrap());
        let late = repo.bucket.compare_and_put(
            MIRROR_KEY,
            &serde_json::to_vec_pretty(&old).unwrap(),
            expected.as_deref(),
        );
        assert!(matches!(late, Err(CasError::Conflict)), "{late:?}");
        // An edit without an effect writes nothing.
        let before = repo.read_mirror().unwrap();
        assert!(!repo.delete_github_mirror_config_sync().unwrap());
        assert_eq!(repo.read_mirror().unwrap(), before);
    }

    #[test]
    fn changing_mirror_target_clears_stale_status() {
        let root = tempfile::TempDir::new().unwrap();
        let bucket_spec = new_bucket(root.path());
        let settings = test_settings();
        let repo =
            Repository::new(&settings, root.path().join("cache-one"), Some(&bucket_spec)).unwrap();
        repo.durably_initialize().unwrap();

        let alpha = repo
            .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                owner: "octocat".to_string(),
                repo: "alpha".to_string(),
                installation_id: Some(1),
                bookmarks: Some(vec!["main".to_string()]),
                force: false,
                enabled: Some(true),
            })
            .unwrap()
            .config
            .unwrap();

        let status = MirrorSyncStatus {
            state: MirrorSyncState::Synced,
            last_attempt_at: Some(10),
            last_success_at: Some(11),
            last_error: None,
            pushed_refs: BTreeMap::from([("main".to_string(), "0123456789abcdef".to_string())]),
        };
        repo.record_github_mirror_status_sync(&alpha, &status)
            .unwrap();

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

        // Changing repo clears status, and a push to the old one that ends only
        // now does not bring it back.
        let beta = repo
            .set_github_mirror_config_sync(SetGitHubMirrorRequest {
                owner: "octocat".to_string(),
                repo: "beta".to_string(),
                installation_id: Some(2),
                bookmarks: Some(vec!["*".to_string()]),
                force: false,
                enabled: None,
            })
            .unwrap()
            .config
            .unwrap();
        assert!(repo.get_github_mirror_status_sync().unwrap().is_none());
        repo.record_github_mirror_status_sync(&alpha, &status)
            .unwrap();
        assert!(repo.get_github_mirror_status_sync().unwrap().is_none());

        // Changing owner also clears status, including across cold recovery.
        repo.record_github_mirror_status_sync(&beta, &status)
            .unwrap();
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

    /// v0.5.0 wrote the settings and the status as two objects.
    #[test]
    fn the_mirror_of_an_old_bucket_keeps_its_status() {
        let root = tempfile::TempDir::new().unwrap();
        let bucket_spec = new_bucket(root.path());
        let disk = root.path().join("cache");
        let repo = Repository::new(&test_settings(), disk, Some(&bucket_spec)).unwrap();
        let config = br#"{"owner":"octocat","repo":"alpha","bookmarks":["main"],"force":false,"enabled":false,"updatedAt":7}"#;
        let status = br#"{"state":"synced","lastSuccessAt":11,"pushedRefs":{"main":"0123"}}"#;
        repo.bucket.put_immutable(MIRROR_KEY, config).unwrap();
        repo.bucket.put_immutable(OLD_STATUS_KEY, status).unwrap();
        assert!(!is_mirror_enabled(config).unwrap());

        let old = repo.get_github_mirror_config_sync().unwrap().unwrap();
        assert_eq!((&*old.repo, old.updated_at), ("alpha", 7));
        let pushed = |repo: &Repository| {
            let status = repo.get_github_mirror_status_sync().unwrap();
            status.map(|status| status.pushed_refs["main"].clone())
        };
        assert_eq!(pushed(&repo).as_deref(), Some("0123"));

        let request = |repo: &str| SetGitHubMirrorRequest {
            owner: "octocat".to_string(),
            repo: repo.to_string(),
            installation_id: None,
            bookmarks: None,
            force: false,
            enabled: Some(true),
        };
        repo.set_github_mirror_config_sync(request("alpha"))
            .unwrap();
        assert_eq!(pushed(&repo).as_deref(), Some("0123"));
        let stored = repo.bucket.get(MIRROR_KEY).unwrap().unwrap();
        assert!(is_mirror_enabled(&stored).unwrap());

        // From the first write on, the old status object has no meaning.
        repo.set_github_mirror_config_sync(request("beta")).unwrap();
        assert_eq!(pushed(&repo), None);
        assert!(repo.delete_github_mirror_config_sync().unwrap());
        assert!(repo.get_github_mirror_config_sync().unwrap().is_none());
        assert_eq!(pushed(&repo), None);
        let stored = repo.bucket.get(MIRROR_KEY).unwrap().unwrap();
        assert!(!is_mirror_enabled(&stored).unwrap());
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
