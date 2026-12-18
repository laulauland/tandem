//! Forge control-plane types for the self-hosted Tailscale forge.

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeGrant {
    pub role: ForgeRole,
    #[serde(default = "default_all_repos")]
    pub repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(repos: &[&str]) -> ForgeGrant {
        ForgeGrant {
            role: ForgeRole::Workspace,
            repos: repos.iter().map(|repo| (*repo).to_string()).collect(),
            workspace: None,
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
        };
        let json = serde_json::to_value(&full).unwrap();
        assert_eq!(json["role"], "admin");
        assert_eq!(json["repos"], serde_json::json!(["*", "team-*"]));
        assert_eq!(json["workspace"], "ws");
        assert_eq!(serde_json::from_value::<ForgeGrant>(json).unwrap(), full);

        let minimal: ForgeGrant = serde_json::from_str(r#"{"role":"readonly"}"#).unwrap();
        assert_eq!(
            minimal,
            ForgeGrant {
                role: ForgeRole::ReadOnly,
                repos: vec!["*".to_string()],
                workspace: None,
            }
        );
        let serialized = serde_json::to_value(&minimal).unwrap();
        assert!(serialized.get("workspace").is_none());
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
        };
        let json = serde_json::to_string(&who).unwrap();
        assert!(json.contains("\"nodeName\":\"node\""));
        assert_eq!(serde_json::from_str::<WhoAmIResponse>(&json).unwrap(), who);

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
}
