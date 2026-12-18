//! Forge control-plane types for the self-hosted Tailscale forge.

use serde::{Deserialize, Serialize};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize,
)]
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
        assert_eq!(serde_json::from_str::<CreateRepoRequest>(&json).unwrap(), create);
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
}
