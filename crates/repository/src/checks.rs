//! Durable CI checks keyed by jj Change ID.
//!
//! Each change's checks live at `checks/<change_id_hex>.json` in the bucket, by
//! name. Keying by Change ID means a check survives a describe or rebase rewrite
//! that changes only the commit ID.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_protocol::forge::{CheckRun, ForgeEvent, ListChecksResponse, ReportCheckRequest};
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_storage::CasError;
use serde::{Deserialize, Serialize};

use crate::{InvalidRequest, Repository};

const CHECKS_KEY_PREFIX: &str = "checks/";
const MAX_CHECK_NAME_CHARS: usize = 128;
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

fn normalize_hex(value: &str, field: &str) -> Result<String> {
    let lower = value.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return Err(invalid_request(format!("{field} is empty")));
    }
    let bytes = from_hex(&lower)
        .map_err(|err| invalid_request(format!("{field} `{value}` is not valid hex: {err}")))?;
    let canonical = to_hex(&bytes);
    if canonical != lower {
        return Err(invalid_request(format!(
            "{field} `{value}` is not canonical hex"
        )));
    }
    Ok(canonical)
}

fn normalize_check_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(invalid_request("check name is empty"));
    }
    if trimmed.chars().count() > MAX_CHECK_NAME_CHARS {
        return Err(invalid_request(format!(
            "check name is longer than {MAX_CHECK_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(|ch| ch.is_ascii_control()) {
        return Err(invalid_request(
            "check name contains an ASCII control character",
        ));
    }
    Ok(trimmed.to_string())
}

fn normalize_optional_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn checks_key(change_id_hex: &str) -> String {
    format!("{CHECKS_KEY_PREFIX}{change_id_hex}.json")
}

#[derive(Default, Serialize, Deserialize)]
struct StoredChecks {
    /// Grows with each write. Without it, the object could get its old bytes
    /// back, and a late write that expects them would replace a newer result.
    revision: u64,
    checks: BTreeMap<String, CheckRun>,
}

fn decode_checks(bytes: &[u8], key: &str) -> Result<StoredChecks> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Current(StoredChecks),
        V0_5(BTreeMap<String, CheckRun>),
    }
    let stored = serde_json::from_slice(bytes);
    Ok(
        match stored.with_context(|| format!("decode checks metadata {key}"))? {
            Stored::Current(stored) => stored,
            Stored::V0_5(checks) => StoredChecks {
                revision: 0,
                checks,
            },
        },
    )
}

impl Repository {
    /// Durably record or update a CI check for a change and broadcast the update.
    pub fn report_check_sync(&self, req: ReportCheckRequest, reporter: String) -> Result<CheckRun> {
        let name = normalize_check_name(&req.name)?;
        let change_id = normalize_hex(&req.change_id, "change id")?;
        let commit_id = normalize_hex(&req.commit_id, "commit id")?;
        let check = CheckRun {
            name: name.clone(),
            change_id: change_id.clone(),
            commit_id,
            status: req.status,
            summary: normalize_optional_text(req.summary.as_deref()),
            url: normalize_optional_text(req.url.as_deref()),
            reporter,
            updated_at: now_unix_secs(),
            duration_ms: req.duration_ms,
        };
        let key = checks_key(&change_id);

        let mut written = false;
        for attempt in 1..=MAX_CAS_ATTEMPTS {
            let (mut stored, expected_etag) = match self
                .bucket
                .get_with_etag(&key)
                .with_context(|| format!("read checks metadata {key}"))?
            {
                Some((bytes, etag)) => (decode_checks(&bytes, &key)?, Some(etag)),
                None => (StoredChecks::default(), None),
            };
            stored.revision += 1;
            stored.checks.insert(name.clone(), check.clone());
            let data = serde_json::to_vec_pretty(&stored).context("encode checks metadata")?;
            match self
                .bucket
                .compare_and_put(&key, &data, expected_etag.as_deref())
            {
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
                    return Err(err.context(format!("write checks metadata {key}")));
                }
            }
        }
        if !written {
            bail!("write checks metadata {key}: lost {MAX_CAS_ATTEMPTS} conditional-put races");
        }

        let _ = self.forge_events.send(ForgeEvent::CheckUpdated {
            check: check.clone(),
        });
        Ok(check)
    }

    /// List stored CI checks, optionally filtered by change, commit, or revision.
    pub fn list_checks_sync(
        &self,
        change_id: Option<&str>,
        commit_id: Option<&str>,
        rev: Option<&str>,
    ) -> Result<ListChecksResponse> {
        let explicit_change = match change_id {
            Some(value) => Some(normalize_hex(value, "change id")?),
            None => None,
        };
        let explicit_commit = match commit_id {
            Some(value) => Some(normalize_hex(value, "commit id")?),
            None => None,
        };
        let rev = rev.map(str::trim).filter(|value| !value.is_empty());

        let selected_change = if let Some(rev) = rev {
            let commit = self.resolve_rev_to_commit(rev)?;
            let rev_change = commit.change_id().hex();
            if explicit_change
                .as_deref()
                .is_some_and(|change| change != rev_change)
            {
                return Ok(ListChecksResponse { checks: Vec::new() });
            }
            Some(rev_change)
        } else {
            explicit_change
        };

        let mut checks = Vec::new();
        if let Some(change) = selected_change {
            let key = checks_key(&change);
            if let Some(bytes) = self
                .bucket
                .get(&key)
                .with_context(|| format!("read checks metadata {key}"))?
            {
                checks.extend(decode_checks(&bytes, &key)?.checks.into_values());
            }
        } else {
            let keys = self
                .bucket
                .list_prefix(CHECKS_KEY_PREFIX)
                .context("list checks metadata in bucket")?;
            for key in keys {
                let Some(rest) = key.strip_prefix(CHECKS_KEY_PREFIX) else {
                    continue;
                };
                if !rest.ends_with(".json") || rest.contains('/') {
                    continue;
                }
                let Some(bytes) = self
                    .bucket
                    .get(&key)
                    .with_context(|| format!("read checks metadata {key}"))?
                else {
                    continue;
                };
                checks.extend(decode_checks(&bytes, &key)?.checks.into_values());
            }
        }

        if let Some(commit) = explicit_commit {
            checks.retain(|check| check.commit_id == commit);
        }
        checks.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(ListChecksResponse { checks })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PublishAuthority;
    use base64::Engine as _;
    use jj_lib::settings::UserSettings;
    use jj_tandem_protocol::forge::{
        CheckStatus, DescribeRequest, FileChange, FileChangeAction, SnapshotRequest,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "tandem-checks-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn test_settings() -> UserSettings {
        UserSettings::from_config_and_home_dir(jj_lib::config::StackedConfig::with_defaults(), None)
            .expect("test settings")
    }

    fn bucket_spec(root: &Path) -> String {
        let bucket = root.join("bucket");
        fs::create_dir_all(&bucket).expect("create bucket dir");
        bucket.to_string_lossy().into_owned()
    }

    fn open_repo(settings: &UserSettings, repo_dir: PathBuf, spec: &str) -> Repository {
        Repository::new(settings, repo_dir, Some(spec)).expect("open repository")
    }

    fn snapshot(repo: &Repository, workspace: &str) -> (String, String) {
        let request = SnapshotRequest {
            expected_version: Some(0),
            base_rev: None,
            description: Some("check target".to_string()),
            sparse_paths: None,
            changes: vec![FileChange {
                path: "a.txt".to_string(),
                action: FileChangeAction::Upsert,
                content_base64: Some(
                    base64::engine::general_purpose::STANDARD.encode(b"hello checks\n"),
                ),
                file_id: None,
                executable: Some(false),
                symlink_target: None,
            }],
        };
        let response = repo
            .snapshot_workspace_sync(workspace, &request, &PublishAuthority::Admin)
            .expect("snapshot");
        (response.change_id, response.commit_id)
    }

    fn report(
        name: &str,
        change_id: &str,
        commit_id: &str,
        status: CheckStatus,
    ) -> ReportCheckRequest {
        ReportCheckRequest {
            name: name.to_string(),
            change_id: change_id.to_string(),
            commit_id: commit_id.to_string(),
            status,
            summary: None,
            url: None,
            duration_ms: None,
        }
    }

    #[test]
    fn a_late_result_cannot_replace_the_result_of_a_new_run() {
        let root = TestTempDir::new("late-check");
        let repo = open_repo(
            &test_settings(),
            root.path().join("repo"),
            &bucket_spec(root.path()),
        );
        let write = |status| {
            repo.report_check_sync(report("lint", "aa", "bb", status), "ci".into())
                .unwrap()
        };
        let key = checks_key("aa");
        // Again when the clock goes to the next second in between.
        for _ in 0..5 {
            let first = write(CheckStatus::Queued);
            let (_, etag) = repo.bucket.get_with_etag(&key).unwrap().unwrap();
            write(CheckStatus::Running);
            if first.updated_at != write(CheckStatus::Queued).updated_at {
                continue;
            }
            let late = repo.bucket.compare_and_put(&key, b"late", Some(&etag));
            assert!(matches!(late, Err(CasError::Conflict)), "{late:?}");
            return;
        }
        panic!("no three reports in the same second");
    }

    #[test]
    fn checks_of_v0_5_0_stay_and_accept_new_ones() {
        let root = TestTempDir::new("old-checks");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&test_settings(), root.path().join("repo"), &spec);
        let check = |name: &str| {
            let check = report(name, "aa", "bb", CheckStatus::Passed);
            repo.report_check_sync(check, "ci".into()).unwrap()
        };
        // The names of the fields of the new object are possible check names.
        let old = BTreeMap::from(["checks", "revision"].map(|name| (name, check(name))));
        let old = serde_json::to_vec_pretty(&old).unwrap();
        repo.bucket.put_overwrite(&checks_key("aa"), &old).unwrap();
        check("lint");
        let mut names: Vec<_> = repo
            .list_checks_sync(Some("aa"), None, None)
            .unwrap()
            .checks;
        names.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<_> = names.iter().map(|check| &check.name[..]).collect();
        assert_eq!(names, ["checks", "lint", "revision"]);
    }

    #[test]
    fn reporting_status_transitions_keeps_sibling_checks() {
        let settings = test_settings();
        let root = TestTempDir::new("transitions");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("repo"), &spec);
        let (change_id, commit_id) = snapshot(&repo, "ws");

        let lint = repo
            .report_check_sync(
                report("lint", &change_id, &commit_id, CheckStatus::Queued),
                "ci-runner".to_string(),
            )
            .expect("queued lint");
        assert_eq!(lint.status, CheckStatus::Queued);
        repo.report_check_sync(
            report("unit", &change_id, &commit_id, CheckStatus::Queued),
            "ci-runner".to_string(),
        )
        .expect("queued unit");

        let key = format!("checks/{change_id}.json");
        assert!(repo.bucket.get(&key).expect("read bucket key").is_some());

        let running = repo
            .report_check_sync(
                report("lint", &change_id, &commit_id, CheckStatus::Running),
                "ci-runner".to_string(),
            )
            .expect("running lint");
        assert_eq!(running.status, CheckStatus::Running);
        let listed = repo
            .list_checks_sync(Some(&change_id), None, None)
            .expect("list checks");
        assert_eq!(listed.checks.len(), 2);
        assert_eq!(
            listed
                .checks
                .iter()
                .find(|check| check.name == "lint")
                .expect("lint present")
                .status,
            CheckStatus::Running
        );
        assert_eq!(
            listed
                .checks
                .iter()
                .find(|check| check.name == "unit")
                .expect("unit present")
                .status,
            CheckStatus::Queued
        );

        let passed = repo
            .report_check_sync(
                report("lint", &change_id, &commit_id, CheckStatus::Passed),
                "ci-runner".to_string(),
            )
            .expect("passed lint");
        assert_eq!(passed.status, CheckStatus::Passed);
        let listed = repo
            .list_checks_sync(Some(&change_id), None, None)
            .expect("list checks after pass");
        assert_eq!(listed.checks.len(), 2);
        assert_eq!(
            listed
                .checks
                .iter()
                .find(|check| check.name == "lint")
                .expect("lint present")
                .status,
            CheckStatus::Passed
        );
        assert_eq!(
            listed
                .checks
                .iter()
                .find(|check| check.name == "unit")
                .expect("unit present")
                .status,
            CheckStatus::Queued
        );

        let stored = repo
            .bucket
            .get(&key)
            .expect("read bucket key")
            .expect("key exists");
        let map = decode_checks(&stored, &key).unwrap().checks;
        assert_eq!(map.len(), 2);
        assert_eq!(map["lint"].status, CheckStatus::Passed);
        assert_eq!(map["unit"].status, CheckStatus::Queued);
    }

    #[test]
    fn concurrent_reporters_on_same_change_never_lose_a_check() {
        let settings = test_settings();
        let root = TestTempDir::new("concurrent");
        let spec = bucket_spec(root.path());
        let repo = Arc::new(open_repo(&settings, root.path().join("repo"), &spec));
        let (change_id, commit_id) = snapshot(&repo, "ws");

        let names = ["lint", "unit", "integration", "bench"];
        let handles: Vec<_> = names
            .into_iter()
            .map(|name| {
                let repo = Arc::clone(&repo);
                let change_id = change_id.clone();
                let commit_id = commit_id.clone();
                std::thread::spawn(move || {
                    repo.report_check_sync(
                        report(name, &change_id, &commit_id, CheckStatus::Passed),
                        format!("runner-{name}"),
                    )
                    .expect("report check");
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("report thread");
        }

        let listed = repo
            .list_checks_sync(Some(&change_id), None, None)
            .expect("list checks");
        let mut listed_names: Vec<&str> = listed
            .checks
            .iter()
            .map(|check| check.name.as_str())
            .collect();
        listed_names.sort();
        let mut expected = names.to_vec();
        expected.sort();
        assert_eq!(listed_names, expected);
        assert_eq!(listed.checks.len(), 4);
    }

    #[test]
    fn listing_filters_by_change_commit_and_rev_across_describe_rewrite() {
        let settings = test_settings();
        let root = TestTempDir::new("filters");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("repo"), &spec);
        let (change_id, old_commit_id) = snapshot(&repo, "ws");

        let other_request = SnapshotRequest {
            expected_version: Some(0),
            base_rev: None,
            description: Some("other".to_string()),
            sparse_paths: None,
            changes: vec![FileChange {
                path: "b.txt".to_string(),
                action: FileChangeAction::Upsert,
                content_base64: Some(base64::engine::general_purpose::STANDARD.encode(b"other\n")),
                file_id: None,
                executable: Some(false),
                symlink_target: None,
            }],
        };
        let other = repo
            .snapshot_workspace_sync("other-ws", &other_request, &PublishAuthority::Admin)
            .expect("other snapshot");

        repo.report_check_sync(
            report("lint", &change_id, &old_commit_id, CheckStatus::Passed),
            "ci".to_string(),
        )
        .expect("report change check");
        repo.report_check_sync(
            report(
                "lint",
                &other.change_id,
                &other.commit_id,
                CheckStatus::Failed,
            ),
            "ci".to_string(),
        )
        .expect("report other change check");

        let by_change = repo
            .list_checks_sync(Some(&change_id), None, None)
            .expect("by change");
        assert_eq!(by_change.checks.len(), 1);
        assert_eq!(by_change.checks[0].change_id, change_id);

        let by_commit = repo
            .list_checks_sync(None, Some(&old_commit_id), None)
            .expect("by commit");
        assert_eq!(by_commit.checks.len(), 1);
        assert_eq!(by_commit.checks[0].commit_id, old_commit_id);

        let all = repo.list_checks_sync(None, None, None).expect("list all");
        assert_eq!(all.checks.len(), 2);

        // Rewrite the commit with a new description: commit ID changes, Change
        // ID stays the same, and the check remains addressable by rev.
        let described = repo
            .describe_workspace_sync(
                "ws",
                &DescribeRequest {
                    expected_version: Some(1),
                    description: "rewritten description".to_string(),
                },
                &PublishAuthority::Admin,
            )
            .expect("describe");
        assert_eq!(described.change_id, change_id);
        assert_ne!(described.commit_id, old_commit_id);

        let by_rev = repo
            .list_checks_sync(None, None, Some("workspace:ws"))
            .expect("by rev after rewrite");
        assert_eq!(by_rev.checks.len(), 1);
        assert_eq!(by_rev.checks[0].name, "lint");
        assert_eq!(by_rev.checks[0].commit_id, old_commit_id);

        let by_new_commit = repo
            .list_checks_sync(None, Some(&described.commit_id), None)
            .expect("by new commit");
        assert!(by_new_commit.checks.is_empty());

        let rev_and_old_commit = repo
            .list_checks_sync(None, Some(&old_commit_id), Some("workspace:ws"))
            .expect("rev plus old commit");
        assert_eq!(rev_and_old_commit.checks.len(), 1);

        let rev_and_wrong_change = repo
            .list_checks_sync(Some(&other.change_id), None, Some("workspace:ws"))
            .expect("rev plus mismatched change");
        assert!(rev_and_wrong_change.checks.is_empty());
    }

    #[test]
    fn cold_recovery_restores_persisted_checks() {
        let settings = test_settings();
        let root = TestTempDir::new("recovery");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("cache-one"), &spec);
        let (change_id, commit_id) = snapshot(&repo, "ws");

        let mut first = report("lint", &change_id, &commit_id, CheckStatus::Passed);
        first.summary = Some("  all good  ".to_string());
        first.url = Some("  https://ci.test/run/1  ".to_string());
        first.duration_ms = Some(42);
        let written = repo
            .report_check_sync(first, "ci-runner".to_string())
            .expect("report lint");
        assert_eq!(written.summary.as_deref(), Some("all good"));
        assert_eq!(written.url.as_deref(), Some("https://ci.test/run/1"));
        assert_eq!(written.duration_ms, Some(42));
        repo.report_check_sync(
            report("unit", &change_id, &commit_id, CheckStatus::Failed),
            "ci-runner".to_string(),
        )
        .expect("report unit");
        drop(repo);

        let cold = open_repo(&settings, root.path().join("cache-two"), &spec);
        let listed = cold
            .list_checks_sync(Some(&change_id), None, None)
            .expect("list after cold recovery");
        assert_eq!(listed.checks.len(), 2);
        let mut names: Vec<&str> = listed
            .checks
            .iter()
            .map(|check| check.name.as_str())
            .collect();
        names.sort();
        assert_eq!(names, vec!["lint", "unit"]);
        let lint = listed
            .checks
            .iter()
            .find(|check| check.name == "lint")
            .expect("lint recovered");
        assert_eq!(lint.status, CheckStatus::Passed);
        assert_eq!(lint.change_id, change_id);
        assert_eq!(lint.commit_id, commit_id);
        assert_eq!(lint.reporter, "ci-runner");
        assert_eq!(lint.duration_ms, Some(42));
    }

    #[test]
    fn rejects_invalid_check_names_and_malformed_hex_ids() {
        let settings = test_settings();
        let root = TestTempDir::new("validation");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("repo"), &spec);
        let (change_id, commit_id) = snapshot(&repo, "ws");

        let bad_names = [
            String::new(),
            "   ".to_string(),
            "lint\nunit".to_string(),
            "bad\tname".to_string(),
            "x".repeat(129),
        ];
        for name in bad_names {
            let err = repo
                .report_check_sync(
                    report(&name, &change_id, &commit_id, CheckStatus::Queued),
                    "ci".to_string(),
                )
                .expect_err("invalid check name must fail");
            assert!(
                err.downcast_ref::<InvalidRequest>().is_some(),
                "expected InvalidRequest for name {name:?}, got {err:#}"
            );
        }

        for (change, commit) in [
            ("zz", commit_id.as_str()),
            ("", commit_id.as_str()),
            ("abc", commit_id.as_str()),
            (change_id.as_str(), "nothex"),
            (change_id.as_str(), ""),
        ] {
            let err = repo
                .report_check_sync(
                    report("lint", change, commit, CheckStatus::Queued),
                    "ci".to_string(),
                )
                .expect_err("malformed hex must fail");
            assert!(
                err.downcast_ref::<InvalidRequest>().is_some(),
                "expected InvalidRequest for {change:?}/{commit:?}, got {err:#}"
            );
        }

        let err = repo
            .list_checks_sync(Some("bad"), None, None)
            .expect_err("bad change id filter");
        assert!(err.downcast_ref::<InvalidRequest>().is_some());
        let err = repo
            .list_checks_sync(None, Some("bad"), None)
            .expect_err("bad commit id filter");
        assert!(err.downcast_ref::<InvalidRequest>().is_some());

        // Uppercase hex is normalized to lowercase and trimmed metadata is stored.
        let upper_change = change_id.to_ascii_uppercase();
        let upper_commit = commit_id.to_ascii_uppercase();
        let mut req = report(
            "  lint  ",
            &upper_change,
            &upper_commit,
            CheckStatus::Passed,
        );
        req.summary = Some("   ".to_string());
        req.url = Some("".to_string());
        let stored = repo
            .report_check_sync(req, "ci".to_string())
            .expect("normalized report");
        assert_eq!(stored.name, "lint");
        assert_eq!(stored.change_id, change_id);
        assert_eq!(stored.commit_id, commit_id);
        assert!(stored.summary.is_none());
        assert!(stored.url.is_none());
    }
}
