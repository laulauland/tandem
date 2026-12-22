//! Forge control-plane types for the self-hosted Tailscale forge.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeRole {
    ReadOnly,
    Workspace,
    Admin,
}

fn default_all_repos() -> Vec<String> {
    vec!["*".to_string()]
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeGrant {
    pub role: ForgeRole,
    #[serde(default = "default_all_repos")]
    pub repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub status_write: bool,
}

impl ForgeGrant {
    pub fn matches_repo(&self, repo: &str) -> bool {
        self.repos.iter().any(|pattern| {
            pattern == repo
                || pattern
                    .strip_suffix('*')
                    .is_some_and(|prefix| repo.starts_with(prefix))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhoAmIResponse {
    pub identity: String,
    pub node_name: Option<String>,
    pub auth_mode: String,
    pub role: ForgeRole,
    pub workspace: Option<String>,
    pub repos: Vec<String>,
    pub grants: Vec<ForgeGrant>,
    #[serde(default)]
    pub can_write_checks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoSummary {
    pub name: String,
    pub description: Option<String>,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListReposResponse {
    pub repos: Vec<RepoSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRepoRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportLocalGitRequest {
    pub path: String,
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportLocalGitResponse {
    pub repo: RepoSummary,
    pub imported_bookmarks: Vec<String>,
    pub head_commit_id: Option<String>,
}

/// A workspace name is a single path segment with a portable character set.
pub fn validate_workspace_name(name: &str) -> Result<(), String> {
    if name == "." || name == ".." {
        return Err(format!("workspace name {name:?} is not allowed"));
    }
    if !(1..=64).contains(&name.len()) {
        return Err(format!(
            "workspace name must be 1 to 64 bytes, got {}",
            name.len()
        ));
    }
    if !name
        .as_bytes()
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(format!("invalid workspace name {name:?}"));
    }
    Ok(())
}

// ─── Object fetch / tree / history DTOs ──────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchTreeRequest {
    pub rev: String,
    #[serde(default)]
    pub sparse_paths: Vec<String>,
    #[serde(default)]
    pub have_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitSummary {
    pub commit_id: String,
    pub change_id: String,
    #[serde(default)]
    pub parents: Vec<String>,
    pub description: String,
    pub author_name: String,
    pub author_email: String,
    pub author_timestamp: i64,
    pub committer_timestamp: i64,
    #[serde(default)]
    pub bookmarks: Vec<String>,
    #[serde(default)]
    pub workspaces: Vec<String>,
    pub has_conflict: bool,
    pub is_empty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogResponse {
    pub commits: Vec<CommitSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffFileStatus {
    Added,
    Modified,
    Removed,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffFileEntry {
    pub path: String,
    pub status: DiffFileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffResponse {
    pub from_commit_id: String,
    pub to_commit_id: String,
    pub files: Vec<DiffFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TreeEntryKind {
    File,
    Symlink,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeEntry {
    pub path: String,
    pub kind: TreeEntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub executable: bool,
    pub conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeListResponse {
    pub commit_id: String,
    pub change_id: String,
    pub tree_id: String,
    pub entries: Vec<TreeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchMatch {
    pub path: String,
    pub line_number: usize,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub commit_id: String,
    pub query: String,
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookmarkSummary {
    pub name: String,
    pub commit_ids: Vec<String>,
    pub is_conflicted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListBookmarksResponse {
    pub bookmarks: Vec<BookmarkSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSummary {
    pub name: String,
    pub commit_id: String,
    pub change_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard_version: Option<u64>,
    pub description: String,
    #[serde(default)]
    pub sparse_paths: Vec<String>,
    pub has_conflict: bool,
    pub sharded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListWorkspacesResponse {
    pub workspaces: Vec<WorkspaceSummary>,
}

// ─── Mutation DTOs ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileChangeAction {
    Upsert,
    Delete,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    pub action: FileChangeAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRequest {
    #[serde(default)]
    pub expected_version: Option<u64>,
    #[serde(default)]
    pub base_rev: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub sparse_paths: Option<Vec<String>>,
    #[serde(default)]
    pub changes: Vec<FileChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotResponse {
    pub workspace: String,
    pub commit_id: String,
    pub change_id: String,
    pub base_commit_id: String,
    pub shard_version: u64,
    pub has_conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewCommitRequest {
    #[serde(default)]
    pub expected_version: Option<u64>,
    #[serde(default)]
    pub parents: Option<Vec<String>>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DescribeRequest {
    #[serde(default)]
    pub expected_version: Option<u64>,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SquashRequest {
    #[serde(default)]
    pub expected_version: Option<u64>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RebaseRequest {
    #[serde(default)]
    pub expected_version: Option<u64>,
    pub destination: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetBookmarkRequest {
    pub rev: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandRequest {
    pub source: String,
    #[serde(default)]
    pub target_bookmark: Option<String>,
    #[serde(default)]
    pub allow_conflicts: Option<bool>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandResponse {
    pub landed_commit_id: String,
    pub change_id: String,
    pub target_bookmark: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_commit_id: Option<String>,
    pub head_version: u64,
    pub has_conflict: bool,
    #[serde(default)]
    pub conflicted_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandConflictBody {
    pub error: String,
    pub conflicted_paths: Vec<String>,
}

// ─── CI Checks ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Queued,
    Running,
    Passed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckRun {
    pub name: String,
    pub change_id: String,
    pub commit_id: String,
    pub status: CheckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub reporter: String,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportCheckRequest {
    pub name: String,
    pub change_id: String,
    pub commit_id: String,
    pub status: CheckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListChecksResponse {
    pub checks: Vec<CheckRun>,
}

// ─── Storage v2 ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageStatsResponse {
    pub backend: String,
    pub location: String,
    pub checkpoint_loaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    pub segment_count: usize,
    pub indexed_objects: usize,
    pub replayed_entries: u64,
    pub nvme_cache_used_bytes: u64,
    pub nvme_cache_max_bytes: u64,
    pub nvme_cache_entries: usize,
    pub nvme_cache_hits: u64,
    pub nvme_cache_misses: u64,
    pub nvme_cache_evictions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactRequest {
    #[serde(default)]
    pub gc: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactResponse {
    pub checkpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_segment_id: Option<String>,
    pub packed_objects: usize,
    pub packed_raw_bytes: u64,
    pub packed_compressed_bytes: u64,
    pub live_segments: usize,
    pub swept_wal_entries: usize,
    pub swept_segments: usize,
    pub swept_checkpoints: usize,
}

// ─── GitHub push mirror ─────────────────────────────────────────────────────

fn default_mirror_bookmarks() -> Vec<String> {
    vec!["main".to_string()]
}

fn default_true() -> bool {
    true
}

/// Validate a GitHub user or organization name.
pub fn validate_github_owner(owner: &str) -> Result<(), String> {
    if !(1..=39).contains(&owner.len()) {
        return Err(format!(
            "GitHub owner must be 1 to 39 bytes, got {}",
            owner.len()
        ));
    }
    let bytes = owner.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return Err(format!(
            "GitHub owner {owner:?} must start and end with an ASCII letter or digit"
        ));
    }
    if owner.contains("--") {
        return Err(format!(
            "GitHub owner {owner:?} must not contain consecutive hyphens"
        ));
    }
    if !bytes
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(format!(
            "GitHub owner {owner:?} may contain only ASCII letters, digits, and '-'"
        ));
    }
    Ok(())
}

/// Validate a GitHub repository name (without a trailing `.git` suffix).
pub fn validate_github_repo(repo: &str) -> Result<(), String> {
    if !(1..=100).contains(&repo.len()) {
        return Err(format!(
            "GitHub repository name must be 1 to 100 bytes, got {}",
            repo.len()
        ));
    }
    if repo == "." || repo == ".." {
        return Err(format!("GitHub repository name {repo:?} is not allowed"));
    }
    if repo.ends_with(".git") {
        return Err(format!(
            "GitHub repository name {repo:?} must not end with '.git'"
        ));
    }
    if !repo
        .as_bytes()
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "GitHub repository name {repo:?} may contain only ASCII letters, digits, '.', '_', and '-'"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MirrorSyncState {
    Idle,
    Synced,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubMirrorConfig {
    pub owner: String,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<u64>,
    #[serde(default = "default_mirror_bookmarks")]
    pub bookmarks: Vec<String>,
    #[serde(default)]
    pub force: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetGitHubMirrorRequest {
    pub owner: String,
    pub repo: String,
    #[serde(default)]
    pub installation_id: Option<u64>,
    #[serde(default)]
    pub bookmarks: Option<Vec<String>>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorSyncStatus {
    pub state: MirrorSyncState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub pushed_refs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubMirrorResponse {
    pub app_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<GitHubMirrorConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<MirrorSyncStatus>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorSyncRequest {
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorSyncResponse {
    pub pushed_refs: BTreeMap<String, String>,
    pub skipped: bool,
    pub status: MirrorSyncStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitHubAppSource {
    None,
    Env,
    Manifest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubAppStatusResponse {
    pub configured: bool,
    pub source: GitHubAppSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_installation_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportGitHubRequest {
    pub owner: String,
    pub repo: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub installation_id: Option<u64>,
    #[serde(default)]
    pub mirror: bool,
    #[serde(default)]
    pub bookmarks: Option<Vec<String>>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportGitHubResponse {
    pub repo: RepoSummary,
    pub imported_bookmarks: Vec<String>,
    pub head_commit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<GitHubMirrorConfig>,
}

// ─── Events ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ForgeEvent {
    HeadsUpdated {
        version: u64,
    },
    WorkspaceUpdated {
        workspace: String,
        commit_id: String,
        change_id: String,
        shard_version: u64,
    },
    RepoLanded {
        target_bookmark: String,
        landed_commit_id: String,
        change_id: String,
        head_version: u64,
    },
    CheckUpdated {
        check: CheckRun,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(repos: &[&str]) -> ForgeGrant {
        ForgeGrant {
            role: ForgeRole::Workspace,
            repos: repos.iter().map(|repo| (*repo).to_string()).collect(),
            workspace: None,
            status_write: false,
        }
    }

    #[test]
    fn grant_matches_exact_wildcard_and_prefix_globs() {
        assert!(grant(&["project"]).matches_repo("project"));
        assert!(!grant(&["project"]).matches_repo("project-other"));
        assert!(grant(&["*"]).matches_repo("anything"));
        assert!(grant(&["mono*"]).matches_repo("monorepo"));
        assert!(grant(&["mono*"]).matches_repo("mono"));
        assert!(!grant(&["mono*"]).matches_repo("other"));
        assert!(!grant(&[]).matches_repo("project"));
    }

    #[test]
    fn grant_json_roundtrip_and_defaults() {
        let full = ForgeGrant {
            role: ForgeRole::Admin,
            repos: vec!["*".to_string(), "team-*".to_string()],
            workspace: Some("ws".to_string()),
            status_write: true,
        };
        let json = serde_json::to_value(&full).unwrap();
        assert_eq!(json["role"], "admin");
        assert_eq!(json["repos"], serde_json::json!(["*", "team-*"]));
        assert_eq!(json["workspace"], "ws");
        assert_eq!(json["statusWrite"], true);
        assert_eq!(serde_json::from_value::<ForgeGrant>(json).unwrap(), full);

        let minimal: ForgeGrant = serde_json::from_str(r#"{"role":"readonly"}"#).unwrap();
        assert_eq!(
            minimal,
            ForgeGrant {
                role: ForgeRole::ReadOnly,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: false,
            }
        );
        let serialized = serde_json::to_value(&minimal).unwrap();
        assert!(serialized.get("workspace").is_none());
        assert!(serialized.get("statusWrite").is_none());
    }

    #[test]
    fn grant_status_write_false_is_omitted_and_true_roundtrips() {
        let disabled = ForgeGrant {
            role: ForgeRole::Workspace,
            repos: vec!["project".to_string()],
            workspace: None,
            status_write: false,
        };
        let json = serde_json::to_value(&disabled).unwrap();
        assert!(json.get("statusWrite").is_none());
        assert_eq!(
            serde_json::from_value::<ForgeGrant>(json).unwrap(),
            disabled
        );

        let enabled: ForgeGrant =
            serde_json::from_str(r#"{"role":"workspace","statusWrite":true}"#).unwrap();
        assert!(enabled.status_write);
        assert_eq!(
            serde_json::to_value(&enabled).unwrap()["statusWrite"],
            serde_json::json!(true)
        );
    }

    #[test]
    fn forge_types_roundtrip_through_json() {
        let who = WhoAmIResponse {
            identity: "user@example.com".to_string(),
            node_name: Some("node".to_string()),
            auth_mode: "tailscale".to_string(),
            role: ForgeRole::Admin,
            workspace: Some("ws".to_string()),
            repos: vec!["project".to_string()],
            grants: vec![grant(&["project"])],
            can_write_checks: true,
        };
        let json = serde_json::to_string(&who).unwrap();
        assert!(json.contains("\"nodeName\":\"node\""));
        assert!(json.contains("\"canWriteChecks\":true"));
        assert_eq!(serde_json::from_str::<WhoAmIResponse>(&json).unwrap(), who);

        let who_minimal: WhoAmIResponse = serde_json::from_str(
            r#"{"identity":"i","nodeName":null,"authMode":"none","role":"readonly","workspace":null,"repos":[],"grants":[]}"#,
        )
        .unwrap();
        assert!(!who_minimal.can_write_checks);

        let repos = ListReposResponse {
            repos: vec![RepoSummary {
                name: "project".to_string(),
                description: None,
                created_at: 42,
            }],
        };
        let json = serde_json::to_string(&repos).unwrap();
        assert!(json.contains("\"createdAt\":42"));
        assert_eq!(
            serde_json::from_str::<ListReposResponse>(&json).unwrap(),
            repos
        );

        let create = CreateRepoRequest {
            name: "project".to_string(),
            description: Some("desc".to_string()),
        };
        let json = serde_json::to_string(&create).unwrap();
        assert_eq!(
            serde_json::from_str::<CreateRepoRequest>(&json).unwrap(),
            create
        );
        assert_eq!(
            serde_json::from_str::<CreateRepoRequest>(r#"{"name":"project"}"#).unwrap(),
            CreateRepoRequest {
                name: "project".to_string(),
                description: None,
            }
        );

        let import = ImportLocalGitRequest {
            path: "/tmp/repo".to_string(),
            branch: Some("main".to_string()),
        };
        let json = serde_json::to_string(&import).unwrap();
        assert_eq!(
            serde_json::from_str::<ImportLocalGitRequest>(&json).unwrap(),
            import
        );

        let response = ImportLocalGitResponse {
            repo: RepoSummary {
                name: "project".to_string(),
                description: Some("desc".to_string()),
                created_at: 7,
            },
            imported_bookmarks: vec!["main".to_string()],
            head_commit_id: Some("deadbeef".to_string()),
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"importedBookmarks\""));
        assert!(json.contains("\"headCommitId\""));
        assert_eq!(
            serde_json::from_str::<ImportLocalGitResponse>(&json).unwrap(),
            response
        );
    }

    #[test]
    fn workspace_name_validation_accepts_allowed_and_rejects_others() {
        for name in [
            "a",
            "A",
            "ws-1",
            "ws_1",
            "foo.bar",
            "a.b-c_d",
            "trailing.",
            &"x".repeat(64),
        ] {
            assert!(
                validate_workspace_name(name).is_ok(),
                "expected acceptance for {name:?}"
            );
        }
        for name in ["", ".", "..", "a/b", "a b", "café", &"x".repeat(65)] {
            assert!(
                validate_workspace_name(name).is_err(),
                "expected rejection for {name:?}"
            );
        }
    }

    #[test]
    fn prefetch_and_log_dtos_roundtrip_and_default() {
        let minimal: PrefetchTreeRequest = serde_json::from_str(r#"{"rev":"main"}"#).unwrap();
        assert_eq!(
            minimal,
            PrefetchTreeRequest {
                rev: "main".to_string(),
                sparse_paths: Vec::new(),
                have_ids: Vec::new(),
            }
        );
        let full = PrefetchTreeRequest {
            rev: "main".to_string(),
            sparse_paths: vec!["src".to_string()],
            have_ids: vec!["ab".to_string()],
        };
        let json = serde_json::to_string(&full).unwrap();
        assert!(json.contains("\"sparsePaths\""));
        assert!(json.contains("\"haveIds\""));
        assert_eq!(
            serde_json::from_str::<PrefetchTreeRequest>(&json).unwrap(),
            full
        );

        let summary: CommitSummary = serde_json::from_str(
            r#"{"commitId":"c","changeId":"ch","description":"d","authorName":"n","authorEmail":"e","authorTimestamp":1,"committerTimestamp":2,"hasConflict":false,"isEmpty":true}"#,
        )
        .unwrap();
        assert!(summary.parents.is_empty());
        assert!(summary.bookmarks.is_empty());
        assert!(summary.workspaces.is_empty());
        let log = LogResponse {
            commits: vec![summary.clone()],
        };
        let json = serde_json::to_string(&log).unwrap();
        assert!(json.contains("\"commitId\":\"c\""));
        assert_eq!(serde_json::from_str::<LogResponse>(&json).unwrap(), log);
    }

    #[test]
    fn diff_tree_and_search_dtos_roundtrip() {
        for (status, text) in [
            (DiffFileStatus::Added, "\"added\""),
            (DiffFileStatus::Modified, "\"modified\""),
            (DiffFileStatus::Removed, "\"removed\""),
            (DiffFileStatus::Conflict, "\"conflict\""),
        ] {
            assert_eq!(serde_json::to_string(&status).unwrap(), text);
            assert_eq!(
                serde_json::from_str::<DiffFileStatus>(text).unwrap(),
                status
            );
        }
        let diff = DiffResponse {
            from_commit_id: "a".to_string(),
            to_commit_id: "b".to_string(),
            files: vec![DiffFileEntry {
                path: "src/lib.rs".to_string(),
                status: DiffFileStatus::Modified,
                old_id: Some("old".to_string()),
                new_id: Some("new".to_string()),
                patch: Some("@@".to_string()),
                binary: false,
            }],
        };
        let json = serde_json::to_string(&diff).unwrap();
        assert!(json.contains("\"fromCommitId\""));
        assert_eq!(serde_json::from_str::<DiffResponse>(&json).unwrap(), diff);
        let entry_json = serde_json::to_string(&DiffFileEntry {
            path: "x".to_string(),
            status: DiffFileStatus::Added,
            old_id: None,
            new_id: None,
            patch: None,
            binary: true,
        })
        .unwrap();
        assert!(!entry_json.contains("oldId"));
        assert!(!entry_json.contains("patch"));

        for (kind, text) in [
            (TreeEntryKind::File, "\"file\""),
            (TreeEntryKind::Symlink, "\"symlink\""),
            (TreeEntryKind::Conflict, "\"conflict\""),
        ] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), text);
            assert_eq!(serde_json::from_str::<TreeEntryKind>(text).unwrap(), kind);
        }
        let tree = TreeListResponse {
            commit_id: "c".to_string(),
            change_id: "ch".to_string(),
            tree_id: "t".to_string(),
            entries: vec![TreeEntry {
                path: "bin".to_string(),
                kind: TreeEntryKind::File,
                id: Some("id".to_string()),
                executable: true,
                conflict: false,
            }],
        };
        let json = serde_json::to_string(&tree).unwrap();
        assert!(json.contains("\"executable\":true"));
        assert_eq!(
            serde_json::from_str::<TreeListResponse>(&json).unwrap(),
            tree
        );

        let search = SearchResponse {
            commit_id: "c".to_string(),
            query: "needle".to_string(),
            matches: vec![SearchMatch {
                path: "a.txt".to_string(),
                line_number: 3,
                line: "needle".to_string(),
            }],
            truncated: true,
        };
        let json = serde_json::to_string(&search).unwrap();
        assert!(json.contains("\"lineNumber\":3"));
        assert_eq!(
            serde_json::from_str::<SearchResponse>(&json).unwrap(),
            search
        );
    }

    #[test]
    fn bookmark_and_workspace_dtos_roundtrip() {
        let bookmarks = ListBookmarksResponse {
            bookmarks: vec![BookmarkSummary {
                name: "main".to_string(),
                commit_ids: vec!["a".to_string()],
                is_conflicted: true,
            }],
        };
        let json = serde_json::to_string(&bookmarks).unwrap();
        assert!(json.contains("\"commitIds\""));
        assert_eq!(
            serde_json::from_str::<ListBookmarksResponse>(&json).unwrap(),
            bookmarks
        );

        let workspace = WorkspaceSummary {
            name: "ws".to_string(),
            commit_id: "c".to_string(),
            change_id: "ch".to_string(),
            base_commit_id: None,
            shard_version: None,
            description: "d".to_string(),
            sparse_paths: Vec::new(),
            has_conflict: false,
            sharded: false,
            updated_at: Some(9),
        };
        let json = serde_json::to_value(&workspace).unwrap();
        assert!(json.get("baseCommitId").is_none());
        assert!(json.get("shardVersion").is_none());
        assert_eq!(json["updatedAt"], 9);
        let back: WorkspaceSummary = serde_json::from_value(json).unwrap();
        assert_eq!(back, workspace);
        let list = ListWorkspacesResponse {
            workspaces: vec![workspace],
        };
        let json = serde_json::to_string(&list).unwrap();
        assert_eq!(
            serde_json::from_str::<ListWorkspacesResponse>(&json).unwrap(),
            list
        );
    }

    #[test]
    fn mutation_request_dtos_roundtrip_and_default() {
        for (action, text) in [
            (FileChangeAction::Upsert, "\"upsert\""),
            (FileChangeAction::Delete, "\"delete\""),
            (FileChangeAction::Symlink, "\"symlink\""),
        ] {
            assert_eq!(serde_json::to_string(&action).unwrap(), text);
            assert_eq!(
                serde_json::from_str::<FileChangeAction>(text).unwrap(),
                action
            );
        }
        let change = FileChange {
            path: "a".to_string(),
            action: FileChangeAction::Upsert,
            content_base64: Some("AA==".to_string()),
            file_id: None,
            executable: Some(true),
            symlink_target: None,
        };
        let json = serde_json::to_value(&change).unwrap();
        assert!(json.get("fileId").is_none());
        assert_eq!(json["contentBase64"], "AA==");
        assert_eq!(serde_json::from_value::<FileChange>(json).unwrap(), change);

        let snapshot: SnapshotRequest = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(
            snapshot,
            SnapshotRequest {
                expected_version: None,
                base_rev: None,
                description: None,
                sparse_paths: None,
                changes: Vec::new(),
            }
        );
        let snapshot = SnapshotRequest {
            expected_version: Some(1),
            base_rev: Some("main".to_string()),
            description: Some("d".to_string()),
            sparse_paths: Some(vec!["src".to_string()]),
            changes: vec![change],
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(json.contains("\"expectedVersion\":1"));
        assert_eq!(
            serde_json::from_str::<SnapshotRequest>(&json).unwrap(),
            snapshot
        );

        let snapshot_response = SnapshotResponse {
            workspace: "ws".to_string(),
            commit_id: "c".to_string(),
            change_id: "ch".to_string(),
            base_commit_id: "b".to_string(),
            shard_version: 4,
            has_conflict: false,
        };
        let json = serde_json::to_string(&snapshot_response).unwrap();
        assert!(json.contains("\"shardVersion\":4"));
        assert_eq!(
            serde_json::from_str::<SnapshotResponse>(&json).unwrap(),
            snapshot_response
        );

        let new_commit: NewCommitRequest = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(
            new_commit,
            NewCommitRequest {
                expected_version: None,
                parents: None,
                description: None,
            }
        );
        let describe: DescribeRequest = serde_json::from_str(r#"{"description":"d"}"#).unwrap();
        assert_eq!(describe.expected_version, None);
        let squash: SquashRequest = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(squash.description, None);
        let rebase: RebaseRequest = serde_json::from_str(r#"{"destination":"main"}"#).unwrap();
        assert_eq!(rebase.destination, "main");
        let bookmark: SetBookmarkRequest = serde_json::from_str(r#"{"rev":"main"}"#).unwrap();
        assert_eq!(bookmark.rev, "main");
        let land = LandRequest {
            source: "ws".to_string(),
            target_bookmark: None,
            allow_conflicts: None,
            message: None,
        };
        let json = serde_json::to_string(&land).unwrap();
        assert!(json.contains("\"source\":\"ws\""));
        let back: LandRequest = serde_json::from_str(r#"{"source":"ws"}"#).unwrap();
        assert_eq!(
            back,
            LandRequest {
                source: "ws".to_string(),
                target_bookmark: None,
                allow_conflicts: None,
                message: None
            }
        );
    }

    #[test]
    fn land_response_and_conflict_body_roundtrip() {
        let response = LandResponse {
            landed_commit_id: "c".to_string(),
            change_id: "ch".to_string(),
            target_bookmark: "main".to_string(),
            previous_commit_id: None,
            head_version: 5,
            has_conflict: true,
            conflicted_paths: vec!["a".to_string()],
        };
        let json = serde_json::to_value(&response).unwrap();
        assert!(json.get("previousCommitId").is_none());
        assert_eq!(json["headVersion"], 5);
        assert_eq!(
            serde_json::from_value::<LandResponse>(json).unwrap(),
            response
        );
        let body: LandConflictBody =
            serde_json::from_str(r#"{"error":"conflict","conflictedPaths":["a","b"]}"#).unwrap();
        assert_eq!(body.conflicted_paths, vec!["a", "b"]);
        let json = serde_json::to_string(&body).unwrap();
        assert!(json.contains("\"conflictedPaths\""));
        assert_eq!(
            serde_json::from_str::<LandConflictBody>(&json).unwrap(),
            body
        );
    }

    #[test]
    fn forge_event_tagging_uses_camel_case_and_distinct_fields() {
        let heads = ForgeEvent::HeadsUpdated { version: 7 };
        let json = serde_json::to_value(&heads).unwrap();
        assert_eq!(json["kind"], "headsUpdated");
        assert_eq!(json["version"], 7);
        assert_eq!(serde_json::from_value::<ForgeEvent>(json).unwrap(), heads);

        let workspace = ForgeEvent::WorkspaceUpdated {
            workspace: "ws".to_string(),
            commit_id: "c".to_string(),
            change_id: "ch".to_string(),
            shard_version: 3,
        };
        let json = serde_json::to_value(&workspace).unwrap();
        assert_eq!(json["kind"], "workspaceUpdated");
        assert_eq!(json["shardVersion"], 3);
        assert!(json.get("version").is_none());
        assert_eq!(
            serde_json::from_value::<ForgeEvent>(json).unwrap(),
            workspace
        );

        let landed = ForgeEvent::RepoLanded {
            target_bookmark: "main".to_string(),
            landed_commit_id: "c".to_string(),
            change_id: "ch".to_string(),
            head_version: 8,
        };
        let json = serde_json::to_value(&landed).unwrap();
        assert_eq!(json["kind"], "repoLanded");
        assert_eq!(json["targetBookmark"], "main");
        assert_eq!(json["landedCommitId"], "c");
        assert_eq!(json["changeId"], "ch");
        assert_eq!(json["headVersion"], 8);
        assert!(json.get("version").is_none());
        assert_eq!(serde_json::from_value::<ForgeEvent>(json).unwrap(), landed);
    }

    #[test]
    fn check_status_serializes_lowercase() {
        for (status, text) in [
            (CheckStatus::Queued, "\"queued\""),
            (CheckStatus::Running, "\"running\""),
            (CheckStatus::Passed, "\"passed\""),
            (CheckStatus::Failed, "\"failed\""),
            (CheckStatus::Cancelled, "\"cancelled\""),
        ] {
            assert_eq!(serde_json::to_string(&status).unwrap(), text);
            assert_eq!(serde_json::from_str::<CheckStatus>(text).unwrap(), status);
        }
    }

    #[test]
    fn check_dtos_roundtrip_through_json() {
        let run = CheckRun {
            name: "ci".to_string(),
            change_id: "ch".to_string(),
            commit_id: "c".to_string(),
            status: CheckStatus::Passed,
            summary: Some("ok".to_string()),
            url: Some("https://example.test/run".to_string()),
            reporter: "runner".to_string(),
            updated_at: 123,
            duration_ms: Some(456),
        };
        let json = serde_json::to_value(&run).unwrap();
        assert_eq!(json["changeId"], "ch");
        assert_eq!(json["commitId"], "c");
        assert_eq!(json["status"], "passed");
        assert_eq!(json["updatedAt"], 123);
        assert_eq!(json["durationMs"], 456);
        assert_eq!(serde_json::from_value::<CheckRun>(json).unwrap(), run);

        let minimal_run: CheckRun = serde_json::from_str(
            r#"{"name":"ci","changeId":"ch","commitId":"c","status":"queued","reporter":"runner","updatedAt":1}"#,
        )
        .unwrap();
        let json = serde_json::to_value(&minimal_run).unwrap();
        assert!(json.get("summary").is_none());
        assert!(json.get("url").is_none());
        assert!(json.get("durationMs").is_none());

        let report = ReportCheckRequest {
            name: "ci".to_string(),
            change_id: "ch".to_string(),
            commit_id: "c".to_string(),
            status: CheckStatus::Failed,
            summary: Some("boom".to_string()),
            url: None,
            duration_ms: Some(10),
        };
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("url").is_none());
        assert_eq!(json["durationMs"], 10);
        assert_eq!(
            serde_json::from_value::<ReportCheckRequest>(json).unwrap(),
            report
        );

        let list = ListChecksResponse {
            checks: vec![run.clone()],
        };
        let json = serde_json::to_string(&list).unwrap();
        assert!(json.contains("\"checks\":["));
        assert_eq!(
            serde_json::from_str::<ListChecksResponse>(&json).unwrap(),
            list
        );
    }

    #[test]
    fn forge_event_check_updated_serializes() {
        let event = ForgeEvent::CheckUpdated {
            check: CheckRun {
                name: "ci".to_string(),
                change_id: "ch".to_string(),
                commit_id: "c".to_string(),
                status: CheckStatus::Running,
                summary: None,
                url: None,
                reporter: "runner".to_string(),
                updated_at: 9,
                duration_ms: None,
            },
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["kind"], "checkUpdated");
        assert!(json.get("version").is_none());
        assert_eq!(json["check"]["name"], "ci");
        assert_eq!(json["check"]["changeId"], "ch");
        assert_eq!(json["check"]["status"], "running");
        assert_eq!(serde_json::from_value::<ForgeEvent>(json).unwrap(), event);
    }

    #[test]
    fn storage_stats_serializes_camel_case_and_roundtrips() {
        let stats = StorageStatsResponse {
            backend: "s3".to_string(),
            location: "bucket/prefix".to_string(),
            checkpoint_loaded: true,
            checkpoint_id: Some("cp-1".to_string()),
            segment_count: 4,
            indexed_objects: 120,
            replayed_entries: 300,
            nvme_cache_used_bytes: 1024,
            nvme_cache_max_bytes: 4096,
            nvme_cache_entries: 8,
            nvme_cache_hits: 50,
            nvme_cache_misses: 5,
            nvme_cache_evictions: 2,
        };
        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["backend"], "s3");
        assert_eq!(json["location"], "bucket/prefix");
        assert_eq!(json["checkpointLoaded"], true);
        assert_eq!(json["checkpointId"], "cp-1");
        assert_eq!(json["segmentCount"], 4);
        assert_eq!(json["indexedObjects"], 120);
        assert_eq!(json["replayedEntries"], 300);
        assert_eq!(json["nvmeCacheUsedBytes"], 1024);
        assert_eq!(json["nvmeCacheMaxBytes"], 4096);
        assert_eq!(json["nvmeCacheEntries"], 8);
        assert_eq!(json["nvmeCacheHits"], 50);
        assert_eq!(json["nvmeCacheMisses"], 5);
        assert_eq!(json["nvmeCacheEvictions"], 2);
        assert_eq!(
            serde_json::from_value::<StorageStatsResponse>(json).unwrap(),
            stats
        );

        let no_checkpoint = StorageStatsResponse {
            checkpoint_id: None,
            ..stats
        };
        let json = serde_json::to_value(&no_checkpoint).unwrap();
        assert!(json.get("checkpointId").is_none());
        assert_eq!(
            serde_json::from_value::<StorageStatsResponse>(json).unwrap(),
            no_checkpoint
        );
    }

    #[test]
    fn compact_request_defaults_gc_to_false_and_roundtrips() {
        let defaulted: CompactRequest = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(defaulted, CompactRequest { gc: false });
        assert_eq!(
            serde_json::from_str::<CompactRequest>(r#"{"gc":false}"#).unwrap(),
            CompactRequest { gc: false }
        );

        let gc = CompactRequest { gc: true };
        let json = serde_json::to_value(&gc).unwrap();
        assert_eq!(json, serde_json::json!({ "gc": true }));
        assert_eq!(serde_json::from_value::<CompactRequest>(json).unwrap(), gc);
    }

    #[test]
    fn compact_response_serializes_camel_case_and_roundtrips() {
        let response = CompactResponse {
            checkpoint_id: "cp-2".to_string(),
            new_segment_id: Some("seg-9".to_string()),
            packed_objects: 30,
            packed_raw_bytes: 9000,
            packed_compressed_bytes: 3000,
            live_segments: 5,
            swept_wal_entries: 40,
            swept_segments: 3,
            swept_checkpoints: 2,
        };
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["checkpointId"], "cp-2");
        assert_eq!(json["newSegmentId"], "seg-9");
        assert_eq!(json["packedObjects"], 30);
        assert_eq!(json["packedRawBytes"], 9000);
        assert_eq!(json["packedCompressedBytes"], 3000);
        assert_eq!(json["liveSegments"], 5);
        assert_eq!(json["sweptWalEntries"], 40);
        assert_eq!(json["sweptSegments"], 3);
        assert_eq!(json["sweptCheckpoints"], 2);
        assert_eq!(
            serde_json::from_value::<CompactResponse>(json).unwrap(),
            response
        );

        let no_segment = CompactResponse {
            new_segment_id: None,
            ..response
        };
        let json = serde_json::to_value(&no_segment).unwrap();
        assert!(json.get("newSegmentId").is_none());
        assert_eq!(
            serde_json::from_value::<CompactResponse>(json).unwrap(),
            no_segment
        );
    }

    #[test]
    fn github_owner_and_repo_validators_enforce_boundaries() {
        for valid in ["a", "laulauland", "my-org-1", &"a".repeat(39)] {
            assert!(validate_github_owner(valid).is_ok(), "owner {valid}");
        }
        for invalid in [
            "",
            "-abc",
            "abc-",
            "a--b",
            "bad_owner",
            "bad/owner",
            &"a".repeat(40),
        ] {
            assert!(validate_github_owner(invalid).is_err(), "owner {invalid}");
        }

        for valid in ["a", "tandem", "my.repo_1-2", &"r".repeat(100)] {
            assert!(validate_github_repo(valid).is_ok(), "repo {valid}");
        }
        for invalid in [
            "",
            ".",
            "..",
            "repo.git",
            "a/b",
            "bad name",
            &"r".repeat(101),
        ] {
            assert!(validate_github_repo(invalid).is_err(), "repo {invalid}");
        }
    }

    #[test]
    fn github_mirror_dtos_defaults_and_roundtrips() {
        let config: GitHubMirrorConfig =
            serde_json::from_str(r#"{"owner":"laulauland","repo":"tandem"}"#).unwrap();
        assert_eq!(config.bookmarks, vec!["main".to_string()]);
        assert!(!config.force);
        assert!(config.enabled);
        assert_eq!(config.updated_at, 0);
        assert!(config.installation_id.is_none());
        let json = serde_json::to_value(&config).unwrap();
        assert!(json.get("installationId").is_none());
        assert_eq!(json["updatedAt"], 0);
        assert_eq!(
            serde_json::from_value::<GitHubMirrorConfig>(json).unwrap(),
            config
        );

        let req: SetGitHubMirrorRequest =
            serde_json::from_str(r#"{"owner":"org","repo":"proj"}"#).unwrap();
        assert!(!req.force);
        assert!(req.enabled.is_none());
        assert!(req.bookmarks.is_none());
        assert!(req.installation_id.is_none());

        let mut pushed_refs = BTreeMap::new();
        pushed_refs.insert("main".to_string(), "deadbeef".to_string());
        let status = MirrorSyncStatus {
            state: MirrorSyncState::Synced,
            last_attempt_at: Some(10),
            last_success_at: Some(10),
            last_error: None,
            pushed_refs: pushed_refs.clone(),
        };
        let status_json = serde_json::to_value(&status).unwrap();
        assert_eq!(status_json["state"], "synced");
        assert!(status_json.get("lastError").is_none());
        assert_eq!(status_json["pushedRefs"]["main"], "deadbeef");
        assert_eq!(
            serde_json::from_value::<MirrorSyncStatus>(status_json).unwrap(),
            status
        );

        let resp = GitHubMirrorResponse {
            app_configured: true,
            config: Some(config),
            status: Some(status.clone()),
        };
        let resp_json = serde_json::to_value(&resp).unwrap();
        assert_eq!(resp_json["appConfigured"], true);
        assert_eq!(
            serde_json::from_value::<GitHubMirrorResponse>(resp_json).unwrap(),
            resp
        );

        let unconfigured = GitHubMirrorResponse {
            app_configured: false,
            config: None,
            status: None,
        };
        let unconfigured_json = serde_json::to_value(&unconfigured).unwrap();
        assert!(unconfigured_json.get("config").is_none());
        assert!(unconfigured_json.get("status").is_none());

        let sync_req: MirrorSyncRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(sync_req, MirrorSyncRequest { force: false });

        let sync_resp = MirrorSyncResponse {
            pushed_refs,
            skipped: false,
            status,
        };
        let sync_json = serde_json::to_value(&sync_resp).unwrap();
        assert_eq!(sync_json["skipped"], false);
        assert_eq!(
            serde_json::from_value::<MirrorSyncResponse>(sync_json).unwrap(),
            sync_resp
        );
    }

    #[test]
    fn github_app_status_and_import_dtos_defaults_and_roundtrips() {
        for (source, text) in [
            (GitHubAppSource::None, "\"none\""),
            (GitHubAppSource::Env, "\"env\""),
            (GitHubAppSource::Manifest, "\"manifest\""),
        ] {
            assert_eq!(serde_json::to_string(&source).unwrap(), text);
            assert_eq!(
                serde_json::from_str::<GitHubAppSource>(text).unwrap(),
                source
            );
        }

        let unconfigured = GitHubAppStatusResponse {
            configured: false,
            source: GitHubAppSource::None,
            app_id: None,
            slug: None,
            name: None,
            html_url: None,
            install_url: None,
            default_installation_id: None,
            setup_url: None,
        };
        let json = serde_json::to_value(&unconfigured).unwrap();
        assert_eq!(json["configured"], false);
        assert_eq!(json["source"], "none");
        assert!(json.get("appId").is_none());
        assert!(json.get("installUrl").is_none());
        assert!(json.get("defaultInstallationId").is_none());
        assert!(json.get("setupUrl").is_none());
        assert_eq!(
            serde_json::from_value::<GitHubAppStatusResponse>(json).unwrap(),
            unconfigured
        );

        let configured = GitHubAppStatusResponse {
            configured: true,
            source: GitHubAppSource::Manifest,
            app_id: Some(12345),
            slug: Some("tandem-forge".to_string()),
            name: Some("Tandem Forge".to_string()),
            html_url: Some("https://github.com/apps/tandem-forge".to_string()),
            install_url: Some("https://github.com/apps/tandem-forge/installations/new".to_string()),
            default_installation_id: Some(67890),
            setup_url: Some("https://forge.ts.net/api/github/setup".to_string()),
        };
        let json = serde_json::to_value(&configured).unwrap();
        assert_eq!(json["appId"], 12345);
        assert_eq!(json["defaultInstallationId"], 67890);
        assert_eq!(
            json["installUrl"],
            "https://github.com/apps/tandem-forge/installations/new"
        );
        assert_eq!(
            serde_json::from_value::<GitHubAppStatusResponse>(json).unwrap(),
            configured
        );

        let import_req: ImportGitHubRequest =
            serde_json::from_str(r#"{"owner":"acme","repo":"widget"}"#).unwrap();
        assert_eq!(
            import_req,
            ImportGitHubRequest {
                owner: "acme".to_string(),
                repo: "widget".to_string(),
                branch: None,
                installation_id: None,
                mirror: false,
                bookmarks: None,
                force: false,
            }
        );

        let import_resp = ImportGitHubResponse {
            repo: RepoSummary {
                name: "widget".to_string(),
                description: None,
                created_at: 99,
            },
            imported_bookmarks: vec!["main".to_string()],
            head_commit_id: Some("abcd".to_string()),
            mirror: None,
        };
        let json = serde_json::to_value(&import_resp).unwrap();
        assert_eq!(json["importedBookmarks"], serde_json::json!(["main"]));
        assert_eq!(json["headCommitId"], "abcd");
        assert!(json.get("mirror").is_none());
        assert_eq!(
            serde_json::from_value::<ImportGitHubResponse>(json).unwrap(),
            import_resp
        );
    }
}
