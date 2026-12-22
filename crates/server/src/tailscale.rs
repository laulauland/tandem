//! Tailscale identity and capability resolution for the forge.
//!
//! The Tailscale daemon's local `WhoIs` API answers who a peer is. Explicit
//! `CapMap` grants under a configured capability key are authoritative when
//! present; otherwise a small, fail-closed set of tag and human-login defaults
//! applies.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use jj_tandem_protocol::forge::{ForgeGrant, ForgeRole};
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;

use crate::auth::Authority;

pub const DEFAULT_TAILSCALE_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
pub const DEFAULT_CAP_KEY: &str = "tandem.dev/cap/forge";

const WHOIS_TIMEOUT: Duration = Duration::from_secs(5);

/// What Tailscale says about a connected peer, reduced to what the forge needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscalePeer {
    pub login_name: Option<String>,
    pub node_name: String,
    pub tags: Vec<String>,
    pub grants: Vec<ForgeGrant>,
}

/// Resolve a peer address to its Tailscale identity.
pub trait PeerResolver: Send + Sync {
    fn whois<'a>(
        &'a self,
        peer: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<TailscalePeer>> + Send + 'a>>;
}

/// Resolve peers through the local `tailscaled` Unix socket.
#[derive(Debug, Clone)]
pub struct TailscaleSocketResolver {
    socket_path: PathBuf,
    cap_key: String,
}

impl TailscaleSocketResolver {
    pub fn new(socket_path: impl Into<PathBuf>, cap_key: impl Into<String>) -> Self {
        Self {
            socket_path: socket_path.into(),
            cap_key: cap_key.into(),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_TAILSCALE_SOCKET, DEFAULT_CAP_KEY)
    }

    async fn whois_inner(&self, peer: SocketAddr) -> Result<TailscalePeer> {
        let mut stream =
            tokio::time::timeout(WHOIS_TIMEOUT, UnixStream::connect(&self.socket_path))
                .await
                .with_context(|| {
                    format!(
                        "timed out connecting to tailscaled at {}",
                        self.socket_path.display()
                    )
                })?
                .with_context(|| {
                    format!("connect to tailscaled at {}", self.socket_path.display())
                })?;

        let addr = whois_addr_query_value(peer);
        let request = format!(
            "GET /localapi/v0/whois?addr={addr} HTTP/1.1\r\nHost: local-tailscaled.sock\r\nConnection: close\r\n\r\n"
        );

        let response = tokio::time::timeout(WHOIS_TIMEOUT, async {
            stream.write_all(request.as_bytes()).await?;
            stream.flush().await?;
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await?;
            Ok::<Vec<u8>, anyhow::Error>(bytes)
        })
        .await
        .map_err(|_| anyhow::anyhow!("tailscaled whois request timed out"))??;

        let body = parse_http_body(&response)?;
        let raw: RawWhoIs =
            serde_json::from_slice(&body).context("decode tailscaled whois response")?;
        parse_whois(raw, &self.cap_key)
    }
}

impl PeerResolver for TailscaleSocketResolver {
    fn whois<'a>(
        &'a self,
        peer: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<TailscalePeer>> + Send + 'a>> {
        Box::pin(self.whois_inner(peer))
    }
}

/// Resolve a peer to the highest authority its grants give, scoped to `repo`.
///
/// Explicit grants win whenever the peer carries any; zero-configuration
/// defaults apply only when `CapMap` named none for the capability key.
/// Anything not explicitly allowed is denied.
pub fn resolve_peer_authority(
    peer: &TailscalePeer,
    repo: Option<&str>,
) -> Option<(Authority, Vec<ForgeGrant>)> {
    if !peer.grants.is_empty() {
        let matched: Vec<ForgeGrant> = peer
            .grants
            .iter()
            .filter(|grant| match repo {
                Some(repo) => grant.matches_repo(repo),
                None => true,
            })
            .cloned()
            .collect();

        let mut best: Option<Authority> = None;
        for grant in &matched {
            let Some(authority) = authority_for_grant(grant, peer) else {
                continue;
            };
            if best
                .as_ref()
                .is_none_or(|current| rank(&authority) > rank(current))
            {
                best = Some(authority);
            }
        }
        return best.map(|authority| (authority, matched));
    }

    if peer.tags.iter().any(|tag| tag == "tag:ci") {
        return Some((
            Authority::ReadOnly,
            vec![ForgeGrant {
                role: ForgeRole::ReadOnly,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: true,
            }],
        ));
    }

    if peer
        .tags
        .iter()
        .any(|tag| tag == "tag:agent" || tag == "tag:sandbox")
        && !peer.node_name.is_empty()
    {
        let node = peer.node_name.clone();
        return Some((
            Authority::Workspace(node.clone()),
            vec![ForgeGrant {
                role: ForgeRole::Workspace,
                repos: vec!["*".to_string()],
                workspace: Some(node),
                status_write: false,
            }],
        ));
    }

    if peer.tags.is_empty() && peer.login_name.is_some() {
        return Some((
            Authority::Admin,
            vec![ForgeGrant {
                role: ForgeRole::Admin,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: true,
            }],
        ));
    }

    None
}

fn authority_for_grant(grant: &ForgeGrant, peer: &TailscalePeer) -> Option<Authority> {
    match grant.role {
        ForgeRole::Admin => Some(Authority::Admin),
        ForgeRole::ReadOnly => Some(Authority::ReadOnly),
        ForgeRole::Workspace => {
            let raw = grant.workspace.as_deref().unwrap_or("$node");
            let workspace = if raw == "$node" {
                peer.node_name.as_str()
            } else {
                raw
            };
            let workspace = workspace.trim();
            if workspace.is_empty() {
                None
            } else {
                Some(Authority::Workspace(workspace.to_string()))
            }
        }
    }
}

fn rank(authority: &Authority) -> u8 {
    match authority {
        Authority::Admin => 3,
        Authority::Workspace(_) => 2,
        Authority::ReadOnly => 1,
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawWhoIs {
    #[serde(default, rename = "Node")]
    node: Option<RawNode>,
    #[serde(default, rename = "UserProfile")]
    user_profile: Option<RawUserProfile>,
    #[serde(default, rename = "CapMap")]
    cap_map: Option<BTreeMap<String, Vec<serde_json::Value>>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawNode {
    #[serde(default, rename = "ComputedName")]
    computed_name: Option<String>,
    #[serde(default, rename = "Name")]
    name: Option<String>,
    #[serde(default, rename = "Tags")]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawUserProfile {
    #[serde(default, rename = "LoginName")]
    login_name: Option<String>,
}

fn parse_whois(raw: RawWhoIs, cap_key: &str) -> Result<TailscalePeer> {
    let RawWhoIs {
        node,
        user_profile,
        cap_map,
    } = raw;
    let node = node.unwrap_or_default();

    let node_name = node
        .computed_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| {
            node.name.as_deref().and_then(|name| {
                let trimmed = name.trim();
                let first = trimmed.split('.').next().unwrap_or(trimmed);
                let first = first.trim_end_matches('.');
                (!first.is_empty()).then(|| first.to_string())
            })
        })
        .unwrap_or_default();

    let login_name = user_profile
        .and_then(|profile| profile.login_name)
        .map(|login| login.trim().to_string())
        .filter(|login| !login.is_empty());

    let tags = node.tags.unwrap_or_default();

    let mut grants = Vec::new();
    if let Some(entries) = cap_map.as_ref().and_then(|map| map.get(cap_key)) {
        for entry in entries {
            match serde_json::from_value::<ForgeGrant>(entry.clone()) {
                Ok(grant) => grants.push(grant),
                Err(_) => {
                    tracing::warn!("ignoring malformed Tailscale forge capability grant");
                }
            }
        }
        if grants.is_empty() {
            bail!("Tailscale forge capability contains no valid grants");
        }
    }

    Ok(TailscalePeer {
        login_name,
        node_name,
        tags,
        grants,
    })
}

fn whois_addr_query_value(peer: SocketAddr) -> String {
    let raw = if peer.port() == 0 {
        peer.ip().to_string()
    } else {
        peer.to_string()
    };
    url::form_urlencoded::byte_serialize(raw.as_bytes()).collect()
}

fn parse_http_body(bytes: &[u8]) -> Result<Vec<u8>> {
    let (header_end, separator_len) = find_header_end(bytes).ok_or_else(|| {
        anyhow::anyhow!("tailscaled whois response has no HTTP header terminator")
    })?;
    let header_text = std::str::from_utf8(&bytes[..header_end])
        .context("tailscaled whois response headers are not UTF-8")?;
    let mut lines = header_text.lines();
    let status_line = lines
        .next()
        .context("tailscaled whois response has no status line")?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        bail!("tailscaled whois response is not HTTP: {status_line:?}");
    }
    let status: u16 = status_parts
        .next()
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("tailscaled whois response has no status code"))?;

    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|coding| coding.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }

    if status != 200 {
        bail!("tailscaled whois returned HTTP {status}");
    }

    let body = &bytes[header_end + separator_len..];
    if chunked {
        decode_chunked(body)
    } else {
        Ok(body.to_vec())
    }
}

fn find_header_end(bytes: &[u8]) -> Option<(usize, usize)> {
    if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
        return Some((index, 4));
    }
    bytes
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|index| (index, 2))
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| anyhow::anyhow!("truncated chunk size line"))?;
        let size_line =
            std::str::from_utf8(&data[..line_end]).context("chunk size line is not UTF-8")?;
        let size_hex = size_line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_hex, 16)
            .with_context(|| format!("invalid chunk size {size_hex:?}"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if size > data.len().saturating_sub(2) {
            bail!("truncated chunk body");
        }
        output.extend_from_slice(&data[..size]);
        if &data[size..size + 2] != b"\r\n" {
            bail!("missing chunk terminator");
        }
        data = &data[size + 2..];
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::net::UnixListener;

    struct MockTailscale {
        _dir: tempfile::TempDir,
        resolver: TailscaleSocketResolver,
        requests: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockTailscale {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn mock_tailscale(respond: impl Fn(&str) -> String + Send + Sync + 'static) -> MockTailscale {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("tailscaled.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let respond = Arc::new(respond);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen);
                let respond = Arc::clone(&respond);
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 4096];
                    let mut request = String::new();
                    loop {
                        let Ok(read) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        request.push_str(&String::from_utf8_lossy(&buffer[..read]));
                        if request.contains("\r\n\r\n") {
                            break;
                        }
                    }
                    seen.lock().unwrap().push(request.clone());
                    let response = respond(&request);
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        MockTailscale {
            _dir: dir,
            resolver: TailscaleSocketResolver::new(socket, DEFAULT_CAP_KEY),
            requests,
            task,
        }
    }

    fn http_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn chunked_response(chunks: &[&str]) -> String {
        let mut response =
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                .to_string();
        for chunk in chunks {
            response.push_str(&format!("{:x}\r\n{}\r\n", chunk.len(), chunk));
        }
        response.push_str("0\r\n\r\n");
        response
    }

    fn peer(socket: SocketAddr) -> SocketAddr {
        socket
    }

    #[tokio::test]
    async fn socket_resolver_reads_cap_map_grants_and_expands_node_workspaces() {
        let admin_body = r#"{
            "Node": {"ComputedName": "admin-node", "Name": "admin-node.tailnet.ts.net.", "Tags": ["tag:server"]},
            "UserProfile": {"LoginName": "admin@example.com"},
            "CapMap": {"tandem.dev/cap/forge": [{"role": "admin", "repos": ["*"]}]}
        }"#;
        let readonly_body = r#"{
            "Node": {"ComputedName": "ci-reader"},
            "CapMap": {"tandem.dev/cap/forge": [
                {"role": "readonly", "repos": ["monorepo"]}
            ]}
        }"#;

        let mock = mock_tailscale(move |request| {
            if request.contains("addr=100.64.0.1 ") {
                http_response(admin_body)
            } else if request.contains("addr=100.64.0.2 ") {
                chunked_response(&[
                    r#"{"Node": {"ComputedName": "agent-7", "Name": "agent-7.tailnet."},"#,
                    r#""UserProfile": {"LoginName": "agent@example.com"},"CapMap": {"tandem.dev/cap/forge": [{"role": "workspace", "repos": ["monorepo"], "workspace": "$node"}]}}"#,
                ])
            } else {
                http_response(readonly_body)
            }
        });

        let admin_addr = peer("100.64.0.1:0".parse().unwrap());
        let admin = mock.resolver.whois(admin_addr).await.unwrap();
        assert_eq!(admin.login_name.as_deref(), Some("admin@example.com"));
        assert_eq!(admin.node_name, "admin-node");
        assert_eq!(admin.tags, vec!["tag:server".to_string()]);
        assert_eq!(
            admin.grants,
            vec![ForgeGrant {
                role: ForgeRole::Admin,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: false,
            }]
        );
        let (authority, matched) = resolve_peer_authority(&admin, Some("monorepo")).unwrap();
        assert_eq!(authority, Authority::Admin);
        assert_eq!(matched.len(), 1);

        let workspace_addr = peer("100.64.0.2:0".parse().unwrap());
        let workspace = mock.resolver.whois(workspace_addr).await.unwrap();
        assert_eq!(workspace.node_name, "agent-7");
        assert_eq!(
            workspace.grants[0].workspace.as_deref(),
            Some("$node"),
            "the raw grant keeps its $node marker; resolution expands it"
        );
        let (authority, matched) = resolve_peer_authority(&workspace, Some("monorepo")).unwrap();
        assert_eq!(authority, Authority::Workspace("agent-7".to_string()));
        assert_eq!(matched.len(), 1);
        assert_eq!(resolve_peer_authority(&workspace, Some("other")), None);

        let readonly_addr = peer("100.64.0.3:0".parse().unwrap());
        let readonly = mock.resolver.whois(readonly_addr).await.unwrap();
        assert_eq!(readonly.login_name, None);
        let (authority, _) = resolve_peer_authority(&readonly, Some("monorepo")).unwrap();
        assert_eq!(authority, Authority::ReadOnly);
        assert_eq!(resolve_peer_authority(&readonly, Some("other")), None);

        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with("GET /localapi/v0/whois?addr=100.64.0.1 HTTP/1.1\r\n"));
        assert!(requests[0].contains("Host: local-tailscaled.sock\r\n"));
    }

    #[tokio::test]
    async fn socket_resolver_handles_chunked_and_falls_back_to_node_name_label() {
        let body = r#"{
            "Node": {"ComputedName": "", "Name": "raw-node.tailnet.ts.net."},
            "CapMap": {}
        }"#;
        let mock = mock_tailscale(move |_| chunked_response(&[&body[..20], &body[20..]]));
        let peer = mock
            .resolver
            .whois("100.64.0.9:0".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(peer.node_name, "raw-node");
        assert_eq!(peer.login_name, None);
        assert!(peer.grants.is_empty());
        assert_eq!(resolve_peer_authority(&peer, None), None);
    }

    #[tokio::test]
    async fn socket_resolver_ignores_malformed_grants_and_rejects_http_errors() {
        let body = r#"{
            "Node": {"ComputedName": "node-a", "Tags": ["tag:ci"]},
            "CapMap": {"tandem.dev/cap/forge": [
                {"role": "not-a-role"},
                {"role": "readonly", "repos": ["monorepo"]}
            ]}
        }"#;
        let mock = mock_tailscale(move |request| {
            if request.contains("addr=100.64.0.10 ") {
                http_response(body)
            } else {
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_string()
            }
        });
        let peer = mock
            .resolver
            .whois("100.64.0.10:0".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(peer.grants.len(), 1);
        assert_eq!(peer.grants[0].role, ForgeRole::ReadOnly);

        let error = mock
            .resolver
            .whois("100.64.0.11:0".parse().unwrap())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("HTTP 403"));
    }

    #[tokio::test]
    async fn unusable_explicit_capability_does_not_enable_login_defaults() {
        for entries in [
            serde_json::json!([]),
            serde_json::json!([{"role": "invalid"}]),
        ] {
            let body = serde_json::json!({
                "UserProfile": {"LoginName": "user@example.com"},
                "CapMap": {DEFAULT_CAP_KEY: entries},
            })
            .to_string();
            let mock = mock_tailscale(move |_| http_response(&body));
            let result = mock.resolver.whois("100.64.0.10:0".parse().unwrap()).await;
            assert!(result.is_err());
        }
    }

    #[test]
    fn oversized_chunk_is_rejected_without_overflow() {
        let chunk = format!("{:x}\r\n", usize::MAX);
        assert!(decode_chunked(chunk.as_bytes()).is_err());
    }

    #[tokio::test]
    async fn zero_config_defaults_are_tag_and_login_based_and_fail_closed() {
        let mock = mock_tailscale(move |request| {
            let body = if request.contains("addr=100.64.1.1 ") {
                r#"{"Node": {"ComputedName": "ci-box", "Tags": ["tag:ci"]}}"#
            } else if request.contains("addr=100.64.1.2 ") {
                r#"{"Node": {"ComputedName": "agent-box", "Tags": ["tag:agent"]}}"#
            } else if request.contains("addr=100.64.1.3 ") {
                r#"{"Node": {"ComputedName": "sandbox-box", "Tags": ["tag:sandbox"]}}"#
            } else if request.contains("addr=100.64.1.4 ") {
                r#"{"Node": {"ComputedName": "laptop"}, "UserProfile": {"LoginName": "human@example.com"}}"#
            } else if request.contains("addr=100.64.1.5 ") {
                r#"{"Node": {"ComputedName": "unknown", "Tags": ["tag:database"]}, "UserProfile": {"LoginName": "human@example.com"}}"#
            } else {
                r#"{"Node": {"ComputedName": "no-identity"}}"#
            };
            http_response(body)
        });

        let ci = resolve_peer_authority(
            &mock
                .resolver
                .whois("100.64.1.1:0".parse().unwrap())
                .await
                .unwrap(),
            Some("project"),
        )
        .unwrap();
        assert_eq!(ci.0, Authority::ReadOnly);
        assert_eq!(
            ci.1,
            vec![ForgeGrant {
                role: ForgeRole::ReadOnly,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: true,
            }]
        );

        let agent_peer = mock
            .resolver
            .whois("100.64.1.2:0".parse().unwrap())
            .await
            .unwrap();
        let agent = resolve_peer_authority(&agent_peer, Some("project")).unwrap();
        assert_eq!(agent.0, Authority::Workspace("agent-box".to_string()));
        assert_eq!(
            agent.1,
            vec![ForgeGrant {
                role: ForgeRole::Workspace,
                repos: vec!["*".to_string()],
                workspace: Some("agent-box".to_string()),
                status_write: false,
            }]
        );

        let sandbox_peer = mock
            .resolver
            .whois("100.64.1.3:0".parse().unwrap())
            .await
            .unwrap();
        let sandbox = resolve_peer_authority(&sandbox_peer, Some("project")).unwrap();
        assert_eq!(sandbox.0, Authority::Workspace("sandbox-box".to_string()));

        let human_peer = mock
            .resolver
            .whois("100.64.1.4:0".parse().unwrap())
            .await
            .unwrap();
        let human = resolve_peer_authority(&human_peer, Some("project")).unwrap();
        assert_eq!(human.0, Authority::Admin);
        assert_eq!(
            human.1,
            vec![ForgeGrant {
                role: ForgeRole::Admin,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: true,
            }]
        );

        let unknown_peer = mock
            .resolver
            .whois("100.64.1.5:0".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(resolve_peer_authority(&unknown_peer, Some("project")), None);

        let anonymous_peer = mock
            .resolver
            .whois("100.64.1.6:0".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(
            resolve_peer_authority(&anonymous_peer, Some("project")),
            None
        );
    }

    #[test]
    fn explicit_grants_pick_the_highest_privilege_among_matching_grants() {
        let peer = TailscalePeer {
            login_name: None,
            node_name: "node".to_string(),
            tags: vec!["tag:ci".to_string()],
            grants: vec![
                ForgeGrant {
                    role: ForgeRole::ReadOnly,
                    repos: vec!["*".to_string()],
                    workspace: None,
                    status_write: false,
                },
                ForgeGrant {
                    role: ForgeRole::Workspace,
                    repos: vec!["project".to_string()],
                    workspace: Some("custom".to_string()),
                    status_write: false,
                },
                ForgeGrant {
                    role: ForgeRole::Admin,
                    repos: vec!["admin-only".to_string()],
                    workspace: None,
                    status_write: false,
                },
            ],
        };
        let (authority, matched) = resolve_peer_authority(&peer, Some("project")).unwrap();
        assert_eq!(authority, Authority::Workspace("custom".to_string()));
        assert_eq!(matched.len(), 2);

        let (authority, matched) = resolve_peer_authority(&peer, Some("admin-only")).unwrap();
        assert_eq!(authority, Authority::Admin);
        assert_eq!(matched.len(), 2);

        let (authority, _) = resolve_peer_authority(&peer, Some("other")).unwrap();
        assert_eq!(authority, Authority::ReadOnly);
    }

    #[test]
    fn workspace_grant_with_empty_expansion_is_not_authority() {
        let peer = TailscalePeer {
            login_name: None,
            node_name: String::new(),
            tags: Vec::new(),
            grants: vec![ForgeGrant {
                role: ForgeRole::Workspace,
                repos: vec!["*".to_string()],
                workspace: None,
                status_write: false,
            }],
        };
        assert_eq!(resolve_peer_authority(&peer, Some("project")), None);
    }

    #[test]
    fn explicit_grants_preserve_status_write_true_and_false() {
        let peer = TailscalePeer {
            login_name: None,
            node_name: "ci-node".to_string(),
            tags: vec!["tag:ci".to_string()],
            grants: vec![
                ForgeGrant {
                    role: ForgeRole::ReadOnly,
                    repos: vec!["can-report".to_string()],
                    workspace: None,
                    status_write: true,
                },
                ForgeGrant {
                    role: ForgeRole::ReadOnly,
                    repos: vec!["no-report".to_string()],
                    workspace: None,
                    status_write: false,
                },
            ],
        };

        let (authority, matched) = resolve_peer_authority(&peer, Some("can-report")).unwrap();
        assert_eq!(authority, Authority::ReadOnly);
        assert_eq!(matched.len(), 1);
        assert!(matched[0].status_write);
        let context = crate::auth::PeerContext {
            identity: "ci-node".to_string(),
            node_name: Some("ci-node".to_string()),
            auth_mode: "tailscale",
            authority,
            grants: matched,
        };
        assert!(context.can_write_checks());
        assert!(context.to_whoami().can_write_checks);

        let (authority, matched) = resolve_peer_authority(&peer, Some("no-report")).unwrap();
        assert_eq!(authority, Authority::ReadOnly);
        assert_eq!(matched.len(), 1);
        assert!(!matched[0].status_write);
        let context = crate::auth::PeerContext {
            identity: "ci-node".to_string(),
            node_name: Some("ci-node".to_string()),
            auth_mode: "tailscale",
            authority,
            grants: matched,
        };
        assert!(!context.can_write_checks());
        assert!(!context.to_whoami().can_write_checks);
    }

    #[test]
    fn whois_addr_encodes_bare_ips_and_ipv6_safely() {
        let ipv4_port: SocketAddr = "100.64.0.5:41234".parse().unwrap();
        assert_eq!(whois_addr_query_value(ipv4_port), "100.64.0.5%3A41234");

        let ipv4_bare: SocketAddr = "100.64.0.5:0".parse().unwrap();
        assert_eq!(whois_addr_query_value(ipv4_bare), "100.64.0.5");

        let ipv6_port: SocketAddr = "[fd7a:115c:a1e0::1]:41234".parse().unwrap();
        assert_eq!(
            whois_addr_query_value(ipv6_port),
            "%5Bfd7a%3A115c%3Aa1e0%3A%3A1%5D%3A41234"
        );

        let ipv6_bare: SocketAddr = "[fd7a:115c:a1e0::1]:0".parse().unwrap();
        assert_eq!(
            whois_addr_query_value(ipv6_bare),
            "fd7a%3A115c%3Aa1e0%3A%3A1"
        );
    }

    #[test]
    fn parse_whois_accepts_null_cap_map_from_real_tailscaled() {
        let raw: RawWhoIs = serde_json::from_str(
            r#"{
                "Node": {"ComputedName": "gondor", "Name": "gondor.example.ts.net."},
                "UserProfile": {"LoginName": "human@example.com"},
                "CapMap": null
            }"#,
        )
        .expect("decode null CapMap");
        let peer = parse_whois(raw, DEFAULT_CAP_KEY).unwrap();
        assert_eq!(peer.node_name, "gondor");
        assert_eq!(peer.login_name.as_deref(), Some("human@example.com"));
        assert!(peer.grants.is_empty());
        let (authority, _) = resolve_peer_authority(&peer, Some("project")).unwrap();
        assert_eq!(authority, Authority::Admin);
    }
}
