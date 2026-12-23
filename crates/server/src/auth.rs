//! Who is asking, and what they are allowed to ask for.
//!
//! Authentication yields an [`Authority`] from either explicit local mode or
//! Tailscale identity plus capability grants. The authority is the single input
//! every mutation check uses; there are no bearer tokens or token stores.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::connect_info::{ConnectInfo, MockConnectInfo};
use axum::http::{Extensions, HeaderMap, StatusCode};
use jj_tandem_protocol::forge::{ForgeGrant, ForgeRole, WhoAmIResponse};
use jj_tandem_repository::PublishAuthority;

use crate::tailscale::{self, PeerResolver, TailscaleSocketResolver};

/// What an authenticated caller may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authority {
    /// Full forge administration and unscoped repository access.
    Admin,
    /// One workspace, named. Mutations are checked against this workspace.
    Workspace(String),
    /// Read-only access: all reads, no mutations.
    ReadOnly,
}

impl Authority {
    pub fn is_admin(&self) -> bool {
        matches!(self, Authority::Admin)
    }

    pub fn is_readonly(&self) -> bool {
        matches!(self, Authority::ReadOnly)
    }

    /// Whether this authority may act on `workspace`.
    pub fn may_act_for(&self, workspace: &str) -> bool {
        match self {
            Authority::Admin => true,
            Authority::Workspace(own) => own == workspace,
            Authority::ReadOnly => false,
        }
    }

    /// The repository publish authority, or `None` when publishing is denied.
    pub fn to_publish_authority(&self) -> Option<PublishAuthority> {
        match self {
            Authority::Admin => Some(PublishAuthority::Admin),
            Authority::Workspace(workspace) => Some(PublishAuthority::Workspace(workspace.clone())),
            Authority::ReadOnly => None,
        }
    }

    pub fn role(&self) -> ForgeRole {
        match self {
            Authority::Admin => ForgeRole::Admin,
            Authority::Workspace(_) => ForgeRole::Workspace,
            Authority::ReadOnly => ForgeRole::ReadOnly,
        }
    }

    pub fn workspace_name(&self) -> Option<&str> {
        match self {
            Authority::Workspace(name) => Some(name),
            Authority::Admin | Authority::ReadOnly => None,
        }
    }
}

/// How the server resolves identities for incoming requests.
#[derive(Clone)]
pub enum AuthMode {
    Tailscale {
        resolver: Arc<dyn PeerResolver>,
        cap_key: String,
    },
    None,
}

/// Operator-facing authentication configuration.
#[derive(Debug, Clone)]
pub enum AuthConfig {
    Tailscale {
        socket_path: PathBuf,
        cap_key: String,
    },
    None,
}

impl AuthConfig {
    pub fn into_mode(self) -> AuthMode {
        match self {
            AuthConfig::Tailscale {
                socket_path,
                cap_key,
            } => AuthMode::Tailscale {
                resolver: Arc::new(TailscaleSocketResolver::new(socket_path, cap_key.clone())),
                cap_key,
            },
            AuthConfig::None => AuthMode::None,
        }
    }
}

/// The authenticated identity and its resolved authority for one request.
#[derive(Debug, Clone)]
pub struct PeerContext {
    pub identity: String,
    pub node_name: Option<String>,
    pub auth_mode: &'static str,
    pub authority: Authority,
    pub grants: Vec<ForgeGrant>,
}

impl PeerContext {
    pub fn can_write_checks(&self) -> bool {
        self.authority.is_admin() || self.grants.iter().any(|grant| grant.status_write)
    }

    pub fn to_whoami(&self) -> WhoAmIResponse {
        let mut repos: Vec<String> = Vec::new();
        for grant in &self.grants {
            for repo in &grant.repos {
                if !repos.contains(repo) {
                    repos.push(repo.clone());
                }
            }
        }
        if repos.is_empty() {
            repos.push("*".to_string());
        }
        WhoAmIResponse {
            identity: self.identity.clone(),
            node_name: self.node_name.clone(),
            auth_mode: self.auth_mode.to_string(),
            role: self.authority.role(),
            workspace: self.authority.workspace_name().map(str::to_string),
            repos,
            grants: self.grants.clone(),
            can_write_checks: self.can_write_checks(),
        }
    }
}

fn wildcard_grant(role: ForgeRole, workspace: Option<String>) -> Vec<ForgeGrant> {
    vec![ForgeGrant {
        role,
        repos: vec!["*".to_string()],
        workspace,
        status_write: false,
    }]
}

fn local_ci_context() -> PeerContext {
    PeerContext {
        identity: "local:ci".to_string(),
        node_name: None,
        auth_mode: "none",
        authority: Authority::ReadOnly,
        grants: vec![ForgeGrant {
            role: ForgeRole::ReadOnly,
            repos: vec!["*".to_string()],
            workspace: None,
            status_write: true,
        }],
    }
}

fn local_context(identity: String, node_name: Option<String>, authority: Authority) -> PeerContext {
    let role = authority.role();
    let workspace = authority.workspace_name().map(str::to_string);
    let grants = wildcard_grant(role, workspace);
    PeerContext {
        identity,
        node_name,
        auth_mode: "none",
        authority,
        grants,
    }
}

fn nonempty_header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The address that the listener, or a test, attached to the request.
pub(crate) fn peer_addr(extensions: &Extensions) -> Option<SocketAddr> {
    let connected = extensions.get::<ConnectInfo<SocketAddr>>();
    let mocked = extensions.get::<MockConnectInfo<SocketAddr>>();
    connected
        .map(|info| info.0)
        .or_else(|| mocked.map(|info| info.0))
}

/// Authenticate a request under `auth_mode` for an optional repository scope.
///
/// Failures carry the HTTP status and a human-readable message suitable for
/// the API error body.
pub async fn authenticate_request(
    auth_mode: &AuthMode,
    peer_addr: Option<SocketAddr>,
    headers: &HeaderMap,
    repo: Option<&str>,
) -> Result<PeerContext, (StatusCode, String)> {
    match auth_mode {
        AuthMode::None => {
            let Some(header) = headers.get("x-tandem-as") else {
                return Ok(local_context("local".to_string(), None, Authority::Admin));
            };
            let value = header
                .to_str()
                .map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        "X-Tandem-As header is not text".to_string(),
                    )
                })?
                .trim();
            match value {
                "admin" => Ok(local_context("local".to_string(), None, Authority::Admin)),
                "readonly" => Ok(local_context(
                    "local:readonly".to_string(),
                    None,
                    Authority::ReadOnly,
                )),
                "ci" => Ok(local_ci_context()),
                other => {
                    if let Some(workspace) = other.strip_prefix("workspace:") {
                        let workspace = workspace.trim();
                        if workspace.is_empty() {
                            return Err((
                                StatusCode::BAD_REQUEST,
                                "X-Tandem-As workspace name is empty".to_string(),
                            ));
                        }
                        return Ok(local_context(
                            format!("local:{workspace}"),
                            Some(workspace.to_string()),
                            Authority::Workspace(workspace.to_string()),
                        ));
                    }
                    Err((
                        StatusCode::BAD_REQUEST,
                        format!("unsupported X-Tandem-As value {other:?}"),
                    ))
                }
            }
        }
        AuthMode::Tailscale {
            resolver,
            cap_key: _,
        } => {
            let Some(addr) = peer_addr else {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "missing peer address for Tailscale authentication".to_string(),
                ));
            };

            if addr.ip().is_loopback() {
                if let Some(forwarded) = headers.get("x-forwarded-for") {
                    let ip = forwarded
                        .to_str()
                        .ok()
                        .and_then(|value| value.split(',').next())
                        .and_then(|value| value.trim().parse::<IpAddr>().ok())
                        .filter(|ip| !ip.to_canonical().is_loopback())
                        .ok_or_else(|| {
                            (
                                StatusCode::UNAUTHORIZED,
                                "invalid forwarded peer address".to_string(),
                            )
                        })?;
                    return resolve_tailscale_peer(resolver.as_ref(), SocketAddr::new(ip, 0), repo)
                        .await;
                }

                if let Some(login) = nonempty_header(headers, "tailscale-user-login") {
                    let node_name = nonempty_header(headers, "tailscale-node-name");
                    let grants = wildcard_grant(ForgeRole::Admin, None);
                    return Ok(PeerContext {
                        identity: login,
                        node_name,
                        auth_mode: "tailscale",
                        authority: Authority::Admin,
                        grants,
                    });
                }

                resolve_tailscale_peer(resolver.as_ref(), addr, repo).await
            } else {
                resolve_tailscale_peer(resolver.as_ref(), addr, repo).await
            }
        }
    }
}

async fn resolve_tailscale_peer(
    resolver: &dyn PeerResolver,
    addr: SocketAddr,
    repo: Option<&str>,
) -> Result<PeerContext, (StatusCode, String)> {
    let peer = resolver.whois(addr).await.map_err(|error| {
        (
            StatusCode::UNAUTHORIZED,
            format!("tailscale whois failed: {error}"),
        )
    })?;

    let Some((authority, grants)) = tailscale::resolve_peer_authority(&peer, repo) else {
        return Err((
            StatusCode::FORBIDDEN,
            "this Tailscale identity has no forge authority for the requested scope".to_string(),
        ));
    };

    let identity = peer
        .login_name
        .clone()
        .unwrap_or_else(|| peer.node_name.clone());
    Ok(PeerContext {
        identity,
        node_name: Some(peer.node_name),
        auth_mode: "tailscale",
        authority,
        grants,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    use anyhow::Result;

    use crate::tailscale::TailscalePeer;

    struct RecordingResolver {
        requested: Mutex<Vec<SocketAddr>>,
        result: Result<TailscalePeer, String>,
    }

    impl RecordingResolver {
        fn new(result: Result<TailscalePeer, String>) -> Self {
            Self {
                requested: Mutex::new(Vec::new()),
                result,
            }
        }

        fn requested(&self) -> Vec<SocketAddr> {
            self.requested.lock().unwrap().clone()
        }
    }

    impl PeerResolver for RecordingResolver {
        fn whois<'a>(
            &'a self,
            peer: SocketAddr,
        ) -> Pin<Box<dyn Future<Output = Result<TailscalePeer>> + Send + 'a>> {
            self.requested.lock().unwrap().push(peer);
            Box::pin(async move {
                match &self.result {
                    Ok(peer) => Ok(peer.clone()),
                    Err(message) => Err(anyhow::anyhow!(message.clone())),
                }
            })
        }
    }

    fn persona(grants: Vec<ForgeGrant>) -> TailscalePeer {
        TailscalePeer {
            login_name: Some("person@example.com".to_string()),
            node_name: "node-1".to_string(),
            tags: Vec::new(),
            grants,
        }
    }

    fn tailscale_mode(resolver: Arc<RecordingResolver>) -> AuthMode {
        AuthMode::Tailscale {
            resolver: resolver.clone(),
            cap_key: tailscale::DEFAULT_CAP_KEY.to_string(),
        }
    }

    #[test]
    fn authority_helpers_expose_role_workspace_and_publish_conversion() {
        let admin = Authority::Admin;
        assert!(admin.is_admin());
        assert!(!admin.is_readonly());
        assert!(admin.may_act_for("anything"));
        assert_eq!(admin.to_publish_authority(), Some(PublishAuthority::Admin));
        assert_eq!(admin.role(), ForgeRole::Admin);
        assert_eq!(admin.workspace_name(), None);

        let workspace = Authority::Workspace("agent-a".to_string());
        assert!(!workspace.is_admin());
        assert!(!workspace.is_readonly());
        assert!(workspace.may_act_for("agent-a"));
        assert!(!workspace.may_act_for("agent-b"));
        assert_eq!(
            workspace.to_publish_authority(),
            Some(PublishAuthority::Workspace("agent-a".to_string()))
        );
        assert_eq!(workspace.role(), ForgeRole::Workspace);
        assert_eq!(workspace.workspace_name(), Some("agent-a"));

        let readonly = Authority::ReadOnly;
        assert!(!readonly.is_admin());
        assert!(readonly.is_readonly());
        assert!(!readonly.may_act_for("agent-a"));
        assert_eq!(readonly.to_publish_authority(), None);
        assert_eq!(readonly.role(), ForgeRole::ReadOnly);
        assert_eq!(readonly.workspace_name(), None);
    }

    #[test]
    fn whoami_deduplicates_repos_and_defaults_to_wildcard() {
        let duplicate = ForgeGrant {
            role: ForgeRole::Workspace,
            repos: vec!["project".into(), "monorepo".into()],
            workspace: Some("ws".into()),
            status_write: false,
        };
        let ctx = PeerContext {
            identity: "local:ws".into(),
            node_name: Some("ws".into()),
            auth_mode: "none",
            authority: Authority::Workspace("ws".into()),
            grants: vec![
                duplicate.clone(),
                ForgeGrant {
                    repos: vec!["project".into()],
                    ..duplicate
                },
            ],
        };
        let who = ctx.to_whoami();
        assert_eq!(
            who.repos,
            vec!["project".to_string(), "monorepo".to_string()]
        );
        assert_eq!(who.role, ForgeRole::Workspace);
        assert_eq!(who.workspace.as_deref(), Some("ws"));
        assert!(!who.can_write_checks);

        let empty = PeerContext {
            identity: "empty".into(),
            node_name: None,
            auth_mode: "none",
            authority: Authority::Admin,
            grants: Vec::new(),
        };
        assert_eq!(empty.to_whoami().repos, vec!["*".to_string()]);
        assert!(empty.to_whoami().can_write_checks);
    }

    #[test]
    fn can_write_checks_honors_admin_and_explicit_status_write_grants() {
        let admin = local_context("local".to_string(), None, Authority::Admin);
        assert!(admin.can_write_checks());
        assert!(admin.to_whoami().can_write_checks);

        let readonly_without = PeerContext {
            identity: "ci-runner".to_string(),
            node_name: None,
            auth_mode: "tailscale",
            authority: Authority::ReadOnly,
            grants: vec![ForgeGrant {
                role: ForgeRole::ReadOnly,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: false,
            }],
        };
        assert!(!readonly_without.can_write_checks());
        assert!(!readonly_without.to_whoami().can_write_checks);

        let readonly_with = PeerContext {
            grants: vec![ForgeGrant {
                role: ForgeRole::ReadOnly,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: true,
            }],
            ..readonly_without.clone()
        };
        assert!(readonly_with.can_write_checks());
        assert!(readonly_with.to_whoami().can_write_checks);

        let workspace_without = local_context(
            "local:ws".to_string(),
            Some("ws".to_string()),
            Authority::Workspace("ws".to_string()),
        );
        assert!(!workspace_without.can_write_checks());

        let workspace_with = PeerContext {
            grants: vec![ForgeGrant {
                role: ForgeRole::Workspace,
                repos: vec!["project".to_string()],
                workspace: Some("ws".to_string()),
                status_write: true,
            }],
            ..workspace_without
        };
        assert!(workspace_with.can_write_checks());
    }

    #[tokio::test]
    async fn auth_none_honors_only_documented_identity_header_values() {
        let mode = AuthMode::None;
        let headers = HeaderMap::new();
        let admin = authenticate_request(&mode, None, &headers, None)
            .await
            .unwrap();
        assert_eq!(admin.identity, "local");
        assert_eq!(admin.authority, Authority::Admin);
        assert_eq!(admin.auth_mode, "none");
        assert_eq!(admin.grants.len(), 1);
        assert_eq!(admin.grants[0].repos, vec!["*".to_string()]);
        assert!(!admin.grants[0].status_write);
        assert!(admin.can_write_checks());

        let mut readonly_headers = HeaderMap::new();
        readonly_headers.insert("x-tandem-as", "readonly".parse().unwrap());
        let readonly = authenticate_request(&mode, None, &readonly_headers, None)
            .await
            .unwrap();
        assert_eq!(readonly.identity, "local:readonly");
        assert_eq!(readonly.authority, Authority::ReadOnly);
        assert!(!readonly.can_write_checks());

        let mut ci_headers = HeaderMap::new();
        ci_headers.insert("x-tandem-as", "ci".parse().unwrap());
        let ci = authenticate_request(&mode, None, &ci_headers, None)
            .await
            .unwrap();
        assert_eq!(ci.identity, "local:ci");
        assert_eq!(ci.authority, Authority::ReadOnly);
        assert_eq!(
            ci.grants,
            vec![ForgeGrant {
                role: ForgeRole::ReadOnly,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: true,
            }]
        );
        assert!(ci.can_write_checks());
        assert!(ci.to_whoami().can_write_checks);

        let mut workspace_headers = HeaderMap::new();
        workspace_headers.insert("x-tandem-as", "workspace:agent-a".parse().unwrap());
        let workspace = authenticate_request(&mode, None, &workspace_headers, None)
            .await
            .unwrap();
        assert_eq!(workspace.identity, "local:agent-a");
        assert_eq!(workspace.node_name.as_deref(), Some("agent-a"));
        assert_eq!(
            workspace.authority,
            Authority::Workspace("agent-a".to_string())
        );
        assert_eq!(
            workspace.grants,
            vec![ForgeGrant {
                role: ForgeRole::Workspace,
                repos: vec!["*".to_string()],
                workspace: Some("agent-a".to_string()),
                status_write: false,
            }]
        );
        assert!(!workspace.can_write_checks());

        for invalid in ["", "root", "workspace:", "workspace:   "] {
            let mut bad = HeaderMap::new();
            bad.insert("x-tandem-as", invalid.parse().unwrap());
            let (status, _) = authenticate_request(&mode, None, &bad, None)
                .await
                .expect_err("invalid identity header must be refused");
            assert_eq!(status, StatusCode::BAD_REQUEST, "for {invalid:?}");
        }
    }

    #[tokio::test]
    async fn tailscale_loopback_proxy_headers_authenticate_a_human_admin() {
        let resolver = Arc::new(RecordingResolver::new(Err("unused".into())));
        let mode = tailscale_mode(resolver.clone());
        let mut headers = HeaderMap::new();
        headers.insert("tailscale-user-login", "human@example.com".parse().unwrap());
        headers.insert("tailscale-node-name", "laptop".parse().unwrap());
        headers.insert("x-tandem-as", "readonly".parse().unwrap());
        let ctx = authenticate_request(
            &mode,
            Some(SocketAddr::from(([127, 0, 0, 1], 5000))),
            &headers,
            Some("project"),
        )
        .await
        .unwrap();
        assert_eq!(ctx.identity, "human@example.com");
        assert_eq!(ctx.node_name.as_deref(), Some("laptop"));
        assert_eq!(ctx.auth_mode, "tailscale");
        assert_eq!(ctx.authority, Authority::Admin);
        assert_eq!(ctx.grants.len(), 1);
        assert_eq!(ctx.grants[0].role, ForgeRole::Admin);
        assert!(resolver.requested().is_empty());
    }

    #[tokio::test]
    async fn invalid_forwarded_peer_does_not_fall_back_to_login_admin() {
        let mode = tailscale_mode(Arc::new(RecordingResolver::new(Err("unused".into()))));
        for value in ["invalid", "127.0.0.1", "::1"] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", value.parse().unwrap());
            headers.insert("tailscale-user-login", "user@example.com".parse().unwrap());
            let err = authenticate_request(
                &mode,
                Some("127.0.0.1:5000".parse().unwrap()),
                &headers,
                None,
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn tailscale_loopback_uses_forwarded_for_and_never_x_tandem_as() {
        let resolver = Arc::new(RecordingResolver::new(Ok(persona(vec![ForgeGrant {
            role: ForgeRole::ReadOnly,
            repos: vec!["project".to_string()],
            workspace: None,
            status_write: false,
        }]))));
        let mode = tailscale_mode(resolver.clone());
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "100.64.0.7, 10.0.0.1".parse().unwrap());
        headers.insert("x-tandem-as", "admin".parse().unwrap());
        let ctx = authenticate_request(
            &mode,
            Some(SocketAddr::from(([127, 0, 0, 1], 5000))),
            &headers,
            Some("project"),
        )
        .await
        .unwrap();
        assert_eq!(ctx.authority, Authority::ReadOnly);
        assert_eq!(
            resolver.requested(),
            vec![SocketAddr::new("100.64.0.7".parse().unwrap(), 0)]
        );
    }

    #[tokio::test]
    async fn tailscale_direct_peer_resolves_and_enforces_repo_scope() {
        let resolver = Arc::new(RecordingResolver::new(Ok(persona(vec![ForgeGrant {
            role: ForgeRole::Workspace,
            repos: vec!["project".to_string()],
            workspace: Some("agent-a".to_string()),
            status_write: false,
        }]))));
        let mode = tailscale_mode(resolver.clone());
        let peer = SocketAddr::new("100.64.0.8".parse().unwrap(), 41000);
        let headers = HeaderMap::new();
        let ctx = authenticate_request(&mode, Some(peer), &headers, Some("project"))
            .await
            .unwrap();
        assert_eq!(ctx.authority, Authority::Workspace("agent-a".to_string()));
        assert_eq!(resolver.requested(), vec![peer]);

        let (status, _) = authenticate_request(&mode, Some(peer), &headers, Some("other"))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn tailscale_failures_are_missing_address_whois_and_denied() {
        let mode = tailscale_mode(Arc::new(RecordingResolver::new(Err(
            "daemon unavailable".into()
        ))));
        let headers = HeaderMap::new();
        let (status, message) = authenticate_request(&mode, None, &headers, None)
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(message.contains("missing peer address"));

        let (status, message) = authenticate_request(
            &mode,
            Some(SocketAddr::new("100.64.0.9".parse().unwrap(), 4000)),
            &headers,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(message.contains("tailscale whois failed"));
        assert!(message.contains("daemon unavailable"));

        let denied = tailscale_mode(Arc::new(RecordingResolver::new(Ok(TailscalePeer {
            login_name: None,
            node_name: "untagged".into(),
            tags: vec!["tag:database".into()],
            grants: Vec::new(),
        }))));
        let (status, _) = authenticate_request(
            &denied,
            Some(SocketAddr::new("100.64.0.10".parse().unwrap(), 4000)),
            &headers,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn tailscale_loopback_forwarded_for_takes_precedence_over_user_login_for_capmap() {
        let resolver = Arc::new(RecordingResolver::new(Ok(persona(vec![ForgeGrant {
            role: ForgeRole::Workspace,
            repos: vec!["allowed".to_string()],
            workspace: Some("laptop".to_string()),
            status_write: false,
        }]))));
        let mode = tailscale_mode(resolver.clone());
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "100.64.0.7, 10.0.0.1".parse().unwrap());
        headers.insert("tailscale-user-login", "human@example.com".parse().unwrap());
        let ctx = authenticate_request(
            &mode,
            Some(SocketAddr::from(([127, 0, 0, 1], 5000))),
            &headers,
            Some("allowed"),
        )
        .await
        .unwrap();
        assert_eq!(ctx.authority, Authority::Workspace("laptop".to_string()));
        assert_eq!(
            resolver.requested(),
            vec![SocketAddr::new("100.64.0.7".parse().unwrap(), 0)]
        );

        let (status, _) = authenticate_request(
            &mode,
            Some(SocketAddr::from(([127, 0, 0, 1], 5000))),
            &headers,
            Some("other"),
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
