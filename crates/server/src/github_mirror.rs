//! GitHub App authentication and one-way Git push mirror worker.
//!
//! Credentials stay strictly in memory and are passed to `git push` only
//! through `GIT_CONFIG_*` environment variables (never in remote URLs, argv,
//! bucket state, or logs).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ring::rand::SystemRandom;
use ring::rsa::KeyPair;
use ring::signature::{KeyPair as _, RSA_PKCS1_SHA256};
use serde::Deserialize;

const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
const DEFAULT_GITHUB_WEB_BASE: &str = "https://github.com";
const GITHUB_API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = concat!("tandem-forge/", env!("CARGO_PKG_VERSION"));
const TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(300);
const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(50 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY_BYTES: usize = 512;

/// Error returned when a GitHub API request or `git push` fails.
///
/// The wrapped message is already redacted of any JWT, installation token, or
/// base64-encoded authorization header.
#[derive(Debug, Clone)]
pub struct MirrorPushError(pub String);

impl std::fmt::Display for MirrorPushError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for MirrorPushError {}

/// Server-wide GitHub App credentials loaded from environment variables.
#[derive(Clone)]
pub struct GitHubAppConfig {
    pub app_id: u64,
    pub private_key_pem: String,
    pub default_installation_id: Option<u64>,
    pub api_base: String,
    pub web_base: String,
}

impl std::fmt::Debug for GitHubAppConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitHubAppConfig")
            .field("app_id", &self.app_id)
            .field("private_key_pem", &"[REDACTED]")
            .field("default_installation_id", &self.default_installation_id)
            .field("api_base", &self.api_base)
            .field("web_base", &self.web_base)
            .finish()
    }
}

impl GitHubAppConfig {
    /// Load GitHub App credentials from `TANDEM_GITHUB_APP_*` environment variables.
    ///
    /// Returns `Ok(None)` when neither the App ID nor either private key
    /// variable is set (empty or whitespace-only values count as unset).
    pub fn from_env() -> Result<Option<Self>> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>> {
        let non_empty = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };

        let app_id_raw = non_empty("TANDEM_GITHUB_APP_ID");
        let key_path = non_empty("TANDEM_GITHUB_APP_PRIVATE_KEY_PATH");
        let key_inline = non_empty("TANDEM_GITHUB_APP_PRIVATE_KEY");

        if app_id_raw.is_none() && key_path.is_none() && key_inline.is_none() {
            return Ok(None);
        }

        let app_id_raw = app_id_raw.ok_or_else(|| {
            anyhow!("GitHub App private key is set, but TANDEM_GITHUB_APP_ID is missing")
        })?;
        let app_id = app_id_raw
            .parse::<u64>()
            .map_err(|error| anyhow!("invalid TANDEM_GITHUB_APP_ID {app_id_raw:?}: {error}"))?;
        if app_id == 0 {
            bail!("TANDEM_GITHUB_APP_ID must be greater than 0");
        }

        let private_key_pem = match (key_path, key_inline) {
            (Some(_), Some(_)) => {
                bail!(
                    "set only one of TANDEM_GITHUB_APP_PRIVATE_KEY_PATH or TANDEM_GITHUB_APP_PRIVATE_KEY"
                );
            }
            (Some(path), None) => std::fs::read_to_string(&path)
                .with_context(|| format!("read GitHub App private key file {path}"))?,
            (None, Some(inline)) => {
                if !inline.contains('\n') && inline.contains("\\n") {
                    inline.replace("\\n", "\n")
                } else {
                    inline
                }
            }
            (None, None) => {
                bail!(
                    "TANDEM_GITHUB_APP_ID is set, but neither TANDEM_GITHUB_APP_PRIVATE_KEY_PATH nor TANDEM_GITHUB_APP_PRIVATE_KEY is set"
                );
            }
        };

        let default_installation_id = match non_empty("TANDEM_GITHUB_APP_INSTALLATION_ID") {
            Some(raw) => {
                let id = raw.parse::<u64>().map_err(|error| {
                    anyhow!("invalid TANDEM_GITHUB_APP_INSTALLATION_ID {raw:?}: {error}")
                })?;
                if id == 0 {
                    bail!("TANDEM_GITHUB_APP_INSTALLATION_ID must be greater than 0");
                }
                Some(id)
            }
            None => None,
        };

        let api_base = non_empty("TANDEM_GITHUB_API_BASE")
            .unwrap_or_else(|| DEFAULT_GITHUB_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        let web_base = non_empty("TANDEM_GITHUB_WEB_BASE")
            .unwrap_or_else(|| DEFAULT_GITHUB_WEB_BASE.to_string())
            .trim_end_matches('/')
            .to_string();

        Ok(Some(Self {
            app_id,
            private_key_pem,
            default_installation_id,
            api_base,
            web_base,
        }))
    }
}

struct CachedToken {
    token: String,
    expires_at: Instant,
}

/// Reusable GitHub App signer, installation-token cache, and Git push runner.
pub struct GitHubAppAuth {
    app_id: u64,
    key_pair: KeyPair,
    default_installation_id: Option<u64>,
    api_base: String,
    web_base: String,
    client: reqwest::Client,
    installation_cache: Mutex<HashMap<(String, String), u64>>,
    token_cache: Mutex<HashMap<(u64, String, String), CachedToken>>,
}

impl std::fmt::Debug for GitHubAppAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitHubAppAuth")
            .field("app_id", &self.app_id)
            .field("default_installation_id", &self.default_installation_id)
            .field("api_base", &self.api_base)
            .field("web_base", &self.web_base)
            .finish()
    }
}

#[derive(Deserialize)]
struct InstallationResponse {
    id: u64,
}

#[derive(Deserialize)]
struct InstallationTokenResponse {
    token: String,
    #[serde(default)]
    expires_at: Option<String>,
}

impl GitHubAppAuth {
    pub fn from_config(config: GitHubAppConfig) -> Result<Self> {
        let key_pair = parse_rsa_private_key_pem(&config.private_key_pem)?;
        let client = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .context("build GitHub HTTP client")?;
        Ok(Self {
            app_id: config.app_id,
            key_pair,
            default_installation_id: config.default_installation_id,
            api_base: config.api_base.trim_end_matches('/').to_string(),
            web_base: config.web_base.trim_end_matches('/').to_string(),
            client,
            installation_cache: Mutex::new(HashMap::new()),
            token_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn app_id(&self) -> u64 {
        self.app_id
    }

    pub fn public_key_der(&self) -> &[u8] {
        self.key_pair.public_key().as_ref()
    }

    /// Mint a short-lived RS256 GitHub App JWT (`iat = now - 60`, `exp = now + 540`).
    pub fn mint_jwt(&self) -> Result<String> {
        let now = jiff::Timestamp::now().as_second();
        let header_json = serde_json::json!({
            "alg": "RS256",
            "typ": "JWT",
        });
        let payload_json = serde_json::json!({
            "iat": now - 60,
            "exp": now + 540,
            "iss": self.app_id.to_string(),
        });
        let header = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header_json)?);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload_json)?);
        let signing_input = format!("{header}.{payload}");
        let mut signature = vec![0u8; self.key_pair.public().modulus_len()];
        let rng = SystemRandom::new();
        self.key_pair
            .sign(
                &RSA_PKCS1_SHA256,
                &rng,
                signing_input.as_bytes(),
                &mut signature,
            )
            .map_err(|_| anyhow!("sign GitHub App JWT failed"))?;
        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(&signature)
        ))
    }

    /// Resolve the GitHub App installation ID for `owner/repo`.
    pub async fn resolve_installation_id(
        &self,
        owner: &str,
        repo: &str,
        override_id: Option<u64>,
    ) -> Result<u64> {
        if let Some(id) = override_id.or(self.default_installation_id) {
            return Ok(id);
        }
        let cache_key = (owner.to_ascii_lowercase(), repo.to_ascii_lowercase());
        if let Some(cached) = self
            .installation_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&cache_key)
            .copied()
        {
            return Ok(cached);
        }

        let jwt = self.mint_jwt()?;
        let url = format!("{}/repos/{owner}/{repo}/installation", self.api_base);
        let response = self
            .client
            .get(&url)
            .bearer_auth(&jwt)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .send()
            .await
            .map_err(|error| {
                mirror_error(format!(
                    "GitHub installation lookup for {owner}/{repo} failed: {}",
                    redact_secrets(&error.to_string(), &[&jwt])
                ))
            })?;

        let status = response.status();
        if !status.is_success() {
            let body = read_error_body(response, &[&jwt]).await;
            return Err(mirror_error(format!(
                "GitHub installation lookup for {owner}/{repo} returned HTTP {status}{body}"
            )));
        }

        let parsed: InstallationResponse = response.json().await.map_err(|error| {
            mirror_error(format!(
                "decode GitHub installation lookup for {owner}/{repo}: {}",
                redact_secrets(&error.to_string(), &[&jwt])
            ))
        })?;

        self.installation_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(cache_key, parsed.id);
        Ok(parsed.id)
    }

    /// Return a cached or freshly minted repository-scoped installation token.
    pub async fn installation_token(
        &self,
        owner: &str,
        repo: &str,
        installation_id: u64,
    ) -> Result<String> {
        let cache_key = (
            installation_id,
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase(),
        );
        if let Some(cached) = self
            .token_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&cache_key)
        {
            if Instant::now() + TOKEN_REFRESH_SKEW < cached.expires_at {
                return Ok(cached.token.clone());
            }
        }

        let jwt = self.mint_jwt()?;
        let url = format!(
            "{}/app/installations/{installation_id}/access_tokens",
            self.api_base
        );
        let request_body = serde_json::json!({
            "repositories": [repo],
            "permissions": {
                "contents": "write",
            },
        });
        let response = self
            .client
            .post(&url)
            .bearer_auth(&jwt)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .json(&request_body)
            .send()
            .await
            .map_err(|error| {
                mirror_error(format!(
                    "GitHub installation token request for {owner}/{repo} failed: {}",
                    redact_secrets(&error.to_string(), &[&jwt])
                ))
            })?;

        let status = response.status();
        if !status.is_success() {
            let body = read_error_body(response, &[&jwt]).await;
            return Err(mirror_error(format!(
                "GitHub installation token request for {owner}/{repo} returned HTTP {status}{body}"
            )));
        }

        let parsed: InstallationTokenResponse = response.json().await.map_err(|error| {
            mirror_error(format!(
                "decode GitHub installation token response for {owner}/{repo}: {}",
                redact_secrets(&error.to_string(), &[&jwt])
            ))
        })?;
        if parsed.token.is_empty() {
            return Err(mirror_error(format!(
                "GitHub installation token response for {owner}/{repo} returned an empty token"
            )));
        }

        let expires_at = parse_token_expiry(parsed.expires_at.as_deref());
        self.token_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                cache_key,
                CachedToken {
                    token: parsed.token.clone(),
                    expires_at,
                },
            );
        Ok(parsed.token)
    }

    /// Push materialized refs to the target GitHub repository using env-only auth.
    pub fn push_refs_sync(
        &self,
        git_dir: &Path,
        owner: &str,
        repo: &str,
        refs: &BTreeMap<String, String>,
        token: &str,
        force: bool,
    ) -> Result<()> {
        if refs.is_empty() {
            return Ok(());
        }

        let remote_url = format!("{}/{owner}/{repo}.git", self.web_base.trim_end_matches('/'));
        let basic_b64 = BASE64_STANDARD.encode(format!("x-access-token:{token}"));
        let auth_header = format!("AUTHORIZATION: basic {basic_b64}");

        let mut command = Command::new("git");
        command
            .arg("--git-dir")
            .arg(git_dir)
            .arg("push");
        if force {
            command.arg("--force");
        }
        command.arg(&remote_url);
        for branch in refs.keys() {
            command.arg(format!("refs/heads/{branch}:refs/heads/{branch}"));
        }
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/bin/true")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("http.{remote_url}.extraHeader"))
            .env("GIT_CONFIG_VALUE_0", &auth_header)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let output = command.output().map_err(|error| {
            mirror_error(format!(
                "spawn git push to {owner}/{repo} failed: {}",
                redact_secrets(&error.to_string(), &[token, basic_b64.as_str()])
            ))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = match (stderr.trim(), stdout.trim()) {
                ("", "") => format!("exited with status {}", output.status),
                (err, "") => err.to_string(),
                ("", out) => out.to_string(),
                (err, out) => format!("{err}\n{out}"),
            };
            let redacted = redact_secrets(&detail, &[token, basic_b64.as_str()]);
            return Err(mirror_error(format!(
                "git push to {owner}/{repo} failed: {redacted}"
            )));
        }
        Ok(())
    }
}

/// Replace every non-empty secret occurrence in `text` with `[REDACTED]`.
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut non_empty: Vec<&str> = secrets
        .iter()
        .copied()
        .filter(|secret| !secret.is_empty())
        .collect();
    non_empty.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut output = text.to_string();
    for secret in non_empty {
        output = output.replace(secret, "[REDACTED]");
    }
    output
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn mirror_error(message: String) -> anyhow::Error {
    anyhow::Error::new(MirrorPushError(message))
}

async fn read_error_body(response: reqwest::Response, secrets: &[&str]) -> String {
    let Ok(bytes) = response.bytes().await else {
        return String::new();
    };
    let slice = if bytes.len() > MAX_ERROR_BODY_BYTES {
        &bytes[..MAX_ERROR_BODY_BYTES]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(": {}", redact_secrets(trimmed, secrets))
    }
}

fn parse_token_expiry(raw: Option<&str>) -> Instant {
    let Some(raw) = raw else {
        return Instant::now() + DEFAULT_TOKEN_TTL;
    };
    let Ok(expires_ts) = raw.parse::<jiff::Timestamp>() else {
        return Instant::now() + DEFAULT_TOKEN_TTL;
    };
    let delta_secs = expires_ts.as_second() - jiff::Timestamp::now().as_second();
    if delta_secs > 0 {
        Instant::now() + Duration::from_secs(delta_secs as u64)
    } else {
        Instant::now()
    }
}

enum PemKind {
    Pkcs1,
    Pkcs8,
}

fn parse_rsa_private_key_pem(pem: &str) -> Result<KeyPair> {
    let trimmed = pem.trim();
    let (kind, begin, end) = if trimmed.contains("-----BEGIN RSA PRIVATE KEY-----") {
        (
            PemKind::Pkcs1,
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----END RSA PRIVATE KEY-----",
        )
    } else if trimmed.contains("-----BEGIN PRIVATE KEY-----") {
        (
            PemKind::Pkcs8,
            "-----BEGIN PRIVATE KEY-----",
            "-----END PRIVATE KEY-----",
        )
    } else {
        bail!("GitHub App private key must be a PKCS#1 or PKCS#8 PEM block");
    };

    let start = trimmed
        .find(begin)
        .map(|index| index + begin.len())
        .ok_or_else(|| anyhow!("GitHub App private key is missing BEGIN marker"))?;
    let rest = &trimmed[start..];
    let finish = rest
        .find(end)
        .ok_or_else(|| anyhow!("GitHub App private key is missing END marker"))?;
    let b64: String = rest[..finish]
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | ' ' | '\t'))
        .collect();
    if b64.is_empty() {
        bail!("GitHub App private key PEM block is empty");
    }
    let der = BASE64_STANDARD
        .decode(&b64)
        .map_err(|_| anyhow!("GitHub App private key PEM block is not valid base64"))?;
    match kind {
        PemKind::Pkcs1 => KeyPair::from_der(&der)
            .map_err(|_| anyhow!("GitHub App PKCS#1 RSA private key is invalid")),
        PemKind::Pkcs8 => KeyPair::from_pkcs8(&der)
            .map_err(|_| anyhow!("GitHub App PKCS#8 RSA private key is invalid")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use jj_tandem_protocol::forge::{
        FileChange, FileChangeAction, MirrorSyncState, SetGitHubMirrorRequest, SnapshotRequest,
    };
    use jj_tandem_repository::PublishAuthority;
    use ring::signature::{UnparsedPublicKey, RSA_PKCS1_2048_8192_SHA256};

    fn run_openssl(args: &[&str], stdin: Option<&[u8]>) -> Vec<u8> {
        let mut command = Command::new("openssl");
        command
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn openssl");
        if let Some(bytes) = stdin {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .expect("openssl stdin")
                .write_all(bytes)
                .expect("write openssl stdin");
        }
        let output = child.wait_with_output().expect("wait for openssl");
        assert!(
            output.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn generate_rsa_pems() -> (String, String) {
        let pkcs8_bytes = run_openssl(
            &[
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ],
            None,
        );
        let pkcs1_bytes = run_openssl(&["rsa", "-traditional"], Some(&pkcs8_bytes));
        let pkcs8 = String::from_utf8(pkcs8_bytes).expect("PKCS#8 UTF-8");
        let pkcs1 = String::from_utf8(pkcs1_bytes).expect("PKCS#1 UTF-8");
        assert!(pkcs8.contains("-----BEGIN PRIVATE KEY-----"));
        assert!(pkcs1.contains("-----BEGIN RSA PRIVATE KEY-----"));
        (pkcs8, pkcs1)
    }

    fn verify_jwt(jwt: &str, public_key_der: &[u8], expected_app_id: u64) {
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT must have 3 segments");
        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["typ"], "JWT");
        let payload: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(payload["iss"], expected_app_id.to_string());
        let iat = payload["iat"].as_i64().unwrap();
        let exp = payload["exp"].as_i64().unwrap();
        assert_eq!(exp - iat, 600);
        let now = jiff::Timestamp::now().as_second();
        assert!(iat <= now && exp > now);

        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, public_key_der)
            .verify(signing_input.as_bytes(), &signature)
            .expect("JWT signature must verify against RSA public key");
    }

    #[test]
    fn config_from_lookup_handles_unset_partial_invalid_and_redacts_debug() {
        assert!(GitHubAppConfig::from_lookup(|_| None).unwrap().is_none());
        assert!(GitHubAppConfig::from_lookup(|_| Some("   \n".to_string()))
            .unwrap()
            .is_none());

        let err = GitHubAppConfig::from_lookup(|key| match key {
            "TANDEM_GITHUB_APP_ID" => Some("123".to_string()),
            _ => None,
        })
        .unwrap_err();
        assert!(err.to_string().contains("TANDEM_GITHUB_APP_PRIVATE_KEY"));

        let err = GitHubAppConfig::from_lookup(|key| match key {
            "TANDEM_GITHUB_APP_PRIVATE_KEY" => Some("inline-key".to_string()),
            _ => None,
        })
        .unwrap_err();
        assert!(err.to_string().contains("TANDEM_GITHUB_APP_ID"));

        let err = GitHubAppConfig::from_lookup(|key| match key {
            "TANDEM_GITHUB_APP_ID" => Some("not-a-number".to_string()),
            "TANDEM_GITHUB_APP_PRIVATE_KEY" => Some("inline-key".to_string()),
            _ => None,
        })
        .unwrap_err();
        assert!(err.to_string().contains("TANDEM_GITHUB_APP_ID"));

        let err = GitHubAppConfig::from_lookup(|key| match key {
            "TANDEM_GITHUB_APP_ID" => Some("42".to_string()),
            "TANDEM_GITHUB_APP_PRIVATE_KEY_PATH" => Some("/tmp/does-not-exist-tandem-key.pem".to_string()),
            _ => None,
        })
        .unwrap_err();
        assert!(err.to_string().contains("does-not-exist-tandem-key.pem"));

        let err = GitHubAppConfig::from_lookup(|key| match key {
            "TANDEM_GITHUB_APP_ID" => Some("42".to_string()),
            "TANDEM_GITHUB_APP_PRIVATE_KEY_PATH" => Some("/tmp/a.pem".to_string()),
            "TANDEM_GITHUB_APP_PRIVATE_KEY" => Some("inline".to_string()),
            _ => None,
        })
        .unwrap_err();
        assert!(err.to_string().contains("only one"));

        let secret_sentinel = "SENSITIVE_PRIVATE_KEY_MATERIAL";
        let config = GitHubAppConfig::from_lookup(|key| match key {
            "TANDEM_GITHUB_APP_ID" => Some("777".to_string()),
            "TANDEM_GITHUB_APP_PRIVATE_KEY" => Some(secret_sentinel.to_string()),
            "TANDEM_GITHUB_APP_INSTALLATION_ID" => Some("99".to_string()),
            "TANDEM_GITHUB_API_BASE" => Some("https://ghe.example/api/v3/".to_string()),
            "TANDEM_GITHUB_WEB_BASE" => Some("https://ghe.example/".to_string()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        assert_eq!(config.app_id, 777);
        assert_eq!(config.default_installation_id, Some(99));
        assert_eq!(config.api_base, "https://ghe.example/api/v3");
        assert_eq!(config.web_base, "https://ghe.example");
        let debug = format!("{config:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(secret_sentinel));
    }

    #[test]
    fn parses_pkcs8_and_pkcs1_keys_and_signs_verifiable_jwt() {
        let (pkcs8, pkcs1) = generate_rsa_pems();
        for (label, pem) in [("pkcs8", pkcs8), ("pkcs1", pkcs1)] {
            let auth = GitHubAppAuth::from_config(GitHubAppConfig {
                app_id: 98765,
                private_key_pem: format!("\n  {pem}\n"),
                default_installation_id: None,
                api_base: DEFAULT_GITHUB_API_BASE.to_string(),
                web_base: DEFAULT_GITHUB_WEB_BASE.to_string(),
            })
            .unwrap_or_else(|error| panic!("{label} key should parse: {error:#}"));
            let jwt = auth.mint_jwt().expect("mint jwt");
            verify_jwt(&jwt, auth.public_key_der(), 98765);
        }
    }

    #[test]
    fn redact_secrets_replaces_every_occurrence() {
        let token = "ghs_super_secret";
        let b64 = BASE64_STANDARD.encode(format!("x-access-token:{token}"));
        let text = format!("failed auth={b64} raw={token} again={token}");
        let redacted = redact_secrets(&text, &[token, b64.as_str(), ""]);
        assert!(!redacted.contains(token));
        assert!(!redacted.contains(&b64));
        assert_eq!(
            redacted,
            "failed auth=[REDACTED] raw=[REDACTED] again=[REDACTED]"
        );
    }

    #[derive(Clone)]
    struct MockGitHubState {
        bare_repo: PathBuf,
        public_key_der: Vec<u8>,
        app_id: u64,
        installation_hits: Arc<AtomicUsize>,
        token_hits: Arc<AtomicUsize>,
        push_hits: Arc<AtomicUsize>,
        fail_push: Arc<AtomicBool>,
        last_token: Arc<Mutex<Option<String>>>,
    }

    fn verify_mock_github_headers(headers: &HeaderMap, state: &MockGitHubState) {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .expect("Authorization header");
        let jwt = auth.strip_prefix("Bearer ").expect("Bearer JWT");
        verify_jwt(jwt, &state.public_key_der, state.app_id);
        assert_eq!(
            headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()),
            Some("application/vnd.github+json")
        );
        assert_eq!(
            headers
                .get("x-github-api-version")
                .and_then(|v| v.to_str().ok()),
            Some(GITHUB_API_VERSION)
        );
        let ua = headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .expect("User-Agent header");
        assert!(ua.starts_with("tandem-forge/"));
    }

    fn check_git_basic_auth(headers: &HeaderMap, state: &MockGitHubState) -> Result<(), Response> {
        let expected_token = state
            .last_token
            .lock()
            .unwrap()
            .clone()
            .expect("token minted before git push");
        let expected_b64 = BASE64_STANDARD.encode(format!("x-access-token:{expected_token}"));
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if auth != format!("basic {expected_b64}") {
            return Err((
                StatusCode::UNAUTHORIZED,
                format!("unexpected auth header: {auth}"),
            )
                .into_response());
        }
        if state.fail_push.load(Ordering::Acquire) {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "simulated remote failure echoing token={expected_token} header={expected_b64}"
                ),
            )
                .into_response());
        }
        Ok(())
    }

    async fn mock_get_installation(
        State(state): State<MockGitHubState>,
        AxumPath((owner, repo)): AxumPath<(String, String)>,
        headers: HeaderMap,
    ) -> Response {
        verify_mock_github_headers(&headers, &state);
        assert_eq!(owner, "acme");
        assert_eq!(repo, "demo");
        state.installation_hits.fetch_add(1, Ordering::AcqRel);
        Json(serde_json::json!({ "id": 4242 })).into_response()
    }

    async fn mock_create_token(
        State(state): State<MockGitHubState>,
        AxumPath(installation_id): AxumPath<u64>,
        headers: HeaderMap,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        verify_mock_github_headers(&headers, &state);
        assert_eq!(installation_id, 4242);
        assert_eq!(
            body,
            serde_json::json!({
                "repositories": ["demo"],
                "permissions": { "contents": "write" }
            })
        );
        let n = state.token_hits.fetch_add(1, Ordering::AcqRel) + 1;
        let token = format!("ghs_mock_secret_token_{n}_abcdef");
        *state.last_token.lock().unwrap() = Some(token.clone());
        let expires_at = (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3600))
            .to_string();
        (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "token": token,
                "expires_at": expires_at,
            })),
        )
            .into_response()
    }

    #[derive(Deserialize)]
    struct InfoRefsQuery {
        service: Option<String>,
    }

    async fn mock_git_info_refs(
        State(state): State<MockGitHubState>,
        AxumPath((owner, repo_git)): AxumPath<(String, String)>,
        Query(query): Query<InfoRefsQuery>,
        headers: HeaderMap,
    ) -> Response {
        assert_eq!(owner, "acme");
        assert_eq!(repo_git, "demo.git");
        assert_eq!(query.service.as_deref(), Some("git-receive-pack"));
        if let Err(response) = check_git_basic_auth(&headers, &state) {
            return response;
        }
        let output = Command::new("git")
            .arg("receive-pack")
            .arg("--stateless-rpc")
            .arg("--advertise-refs")
            .arg(&state.bare_repo)
            .output()
            .expect("git advertise-refs");
        assert!(
            output.status.success(),
            "advertise-refs failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let announce = b"# service=git-receive-pack\n";
        let mut payload = format!("{:04x}", announce.len() + 4).into_bytes();
        payload.extend_from_slice(announce);
        payload.extend_from_slice(b"0000");
        payload.extend_from_slice(&output.stdout);
        (
            [(
                header::CONTENT_TYPE,
                "application/x-git-receive-pack-advertisement",
            )],
            payload,
        )
            .into_response()
    }

    async fn mock_git_receive_pack(
        State(state): State<MockGitHubState>,
        AxumPath((owner, repo_git)): AxumPath<(String, String)>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        assert_eq!(owner, "acme");
        assert_eq!(repo_git, "demo.git");
        if let Err(response) = check_git_basic_auth(&headers, &state) {
            return response;
        }
        state.push_hits.fetch_add(1, Ordering::AcqRel);
        let mut child = Command::new("git")
            .arg("receive-pack")
            .arg("--stateless-rpc")
            .arg(&state.bare_repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git receive-pack");
        {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .expect("receive-pack stdin")
                .write_all(&body)
                .expect("write pack body");
        }
        let output = child.wait_with_output().expect("wait receive-pack");
        assert!(
            output.status.success(),
            "receive-pack failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        (
            [(header::CONTENT_TYPE, "application/x-git-receive-pack-result")],
            output.stdout,
        )
            .into_response()
    }

    fn git_bytes(git_dir: &Path, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(git_dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn snapshot_and_point_main(
        server: &crate::Server,
        base_rev: Option<&str>,
        content: &[u8],
    ) -> String {
        if let Some(parent) = base_rev {
            server
                .new_workspace_commit_sync(
                    "agent-a",
                    &jj_tandem_protocol::forge::NewCommitRequest {
                        expected_version: None,
                        parents: Some(vec![parent.to_string()]),
                        description: Some("next mirror commit".to_string()),
                    },
                    &PublishAuthority::Admin,
                )
                .expect("new workspace commit");
        }
        let snapshot = server
            .snapshot_workspace_sync(
                "agent-a",
                &SnapshotRequest {
                    expected_version: None,
                    base_rev: None,
                    description: Some("mirror commit".to_string()),
                    sparse_paths: None,
                    changes: vec![FileChange {
                        path: "hello.txt".to_string(),
                        action: FileChangeAction::Upsert,
                        content_base64: Some(BASE64_STANDARD.encode(content)),
                        file_id: None,
                        executable: None,
                        symlink_target: None,
                    }],
                },
                &PublishAuthority::Admin,
            )
            .expect("snapshot workspace");
        server
            .set_bookmark_sync("main", &snapshot.commit_id, &PublishAuthority::Admin)
            .expect("set main bookmark");
        snapshot.commit_id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn end_to_end_mirror_sync_caches_tokens_skips_noop_and_redacts_errors() {
        let temp = tempfile::tempdir().unwrap();
        let bare_repo = temp.path().join("remote.git");
        let init = Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(&bare_repo)
            .output()
            .expect("init bare git repo");
        assert!(init.status.success());

        let (pkcs8_pem, _) = generate_rsa_pems();
        let temp_auth = GitHubAppAuth::from_config(GitHubAppConfig {
            app_id: 5511,
            private_key_pem: pkcs8_pem.clone(),
            default_installation_id: None,
            api_base: "http://placeholder".to_string(),
            web_base: "http://placeholder".to_string(),
        })
        .unwrap();

        let mock_state = MockGitHubState {
            bare_repo: bare_repo.clone(),
            public_key_der: temp_auth.public_key_der().to_vec(),
            app_id: 5511,
            installation_hits: Arc::new(AtomicUsize::new(0)),
            token_hits: Arc::new(AtomicUsize::new(0)),
            push_hits: Arc::new(AtomicUsize::new(0)),
            fail_push: Arc::new(AtomicBool::new(false)),
            last_token: Arc::new(Mutex::new(None)),
        };

        let mock_router = Router::new()
            .route(
                "/repos/{owner}/{repo}/installation",
                get(mock_get_installation),
            )
            .route(
                "/app/installations/{installation_id}/access_tokens",
                post(mock_create_token),
            )
            .route(
                "/{owner}/{repo_git}/info/refs",
                get(mock_git_info_refs),
            )
            .route(
                "/{owner}/{repo_git}/git-receive-pack",
                post(mock_git_receive_pack),
            )
            .with_state(mock_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let mock_server = tokio::spawn(async move {
            axum::serve(listener, mock_router).await.unwrap();
        });

        let auth = Arc::new(
            GitHubAppAuth::from_config(GitHubAppConfig {
                app_id: 5511,
                private_key_pem: pkcs8_pem,
                default_installation_id: None,
                api_base: base_url.clone(),
                web_base: base_url.clone(),
            })
            .unwrap(),
        );

        let bucket = temp.path().join("bucket");
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(&bucket).unwrap();
        let server = Arc::new(
            crate::Server::new(
                repo_dir,
                Some(bucket.to_string_lossy().as_ref()),
                crate::AuthMode::None,
            )
            .unwrap()
            .with_github_app(Some(Arc::clone(&auth))),
        );
        server.durably_initialize().unwrap();

        server
            .set_github_mirror_sync(SetGitHubMirrorRequest {
                owner: "acme".to_string(),
                repo: "demo".to_string(),
                installation_id: None,
                bookmarks: Some(vec!["main".to_string()]),
                force: false,
                enabled: Some(true),
            })
            .unwrap();

        let first_bytes = b"mirror bytes v1 \x00\xff\n".to_vec();
        let first_commit = snapshot_and_point_main(&server, None, &first_bytes);

        let first_sync = server.sync_github_mirror(true, false).await.unwrap();
        assert!(!first_sync.skipped);
        assert_eq!(first_sync.status.state, MirrorSyncState::Synced);
        assert_eq!(
            first_sync.pushed_refs.get("main").map(String::as_str),
            Some(first_commit.as_str())
        );
        assert!(first_sync.status.last_error.is_none());
        let first_success_at = first_sync.status.last_success_at.expect("last_success_at");
        assert_eq!(
            git_bytes(&bare_repo, &["show", "refs/heads/main:hello.txt"]),
            first_bytes
        );
        assert_eq!(mock_state.installation_hits.load(Ordering::Acquire), 1);
        assert_eq!(mock_state.token_hits.load(Ordering::Acquire), 1);
        assert_eq!(mock_state.push_hits.load(Ordering::Acquire), 1);

        // Unchanged bookmarks hit the O(1) skip path.
        let skipped = server.sync_github_mirror(false, false).await.unwrap();
        assert!(skipped.skipped);
        assert_eq!(skipped.status.state, MirrorSyncState::Synced);
        assert_eq!(mock_state.installation_hits.load(Ordering::Acquire), 1);
        assert_eq!(mock_state.token_hits.load(Ordering::Acquire), 1);
        assert_eq!(mock_state.push_hits.load(Ordering::Acquire), 1);

        // Second commit reuses both installation ID and installation token caches.
        let second_bytes = b"mirror bytes v2\n".to_vec();
        let second_commit = snapshot_and_point_main(&server, Some(&first_commit), &second_bytes);
        let second_sync = server.sync_github_mirror(false, false).await.unwrap();
        assert!(!second_sync.skipped);
        assert_eq!(
            second_sync.pushed_refs.get("main").map(String::as_str),
            Some(second_commit.as_str())
        );
        assert_eq!(
            git_bytes(&bare_repo, &["show", "refs/heads/main:hello.txt"]),
            second_bytes
        );
        assert_eq!(mock_state.installation_hits.load(Ordering::Acquire), 1);
        assert_eq!(mock_state.token_hits.load(Ordering::Acquire), 1);
        assert_eq!(mock_state.push_hits.load(Ordering::Acquire), 2);
        let second_success_at = second_sync.status.last_success_at.expect("second success");

        // Failure echoing raw token and base64 header must be redacted in error and status.json.
        let third_bytes = b"mirror bytes v3\n".to_vec();
        let _third_commit = snapshot_and_point_main(&server, Some(&second_commit), &third_bytes);
        mock_state.fail_push.store(true, Ordering::Release);
        let error = server.sync_github_mirror(true, false).await.unwrap_err();
        assert!(error.downcast_ref::<MirrorPushError>().is_some());
        let token = mock_state.last_token.lock().unwrap().clone().unwrap();
        let b64 = BASE64_STANDARD.encode(format!("x-access-token:{token}"));
        let err_text = format!("{error:#}");
        assert!(err_text.contains("[REDACTED]"));
        assert!(!err_text.contains(&token));
        assert!(!err_text.contains(&b64));

        let persisted = server.get_github_mirror_sync().unwrap();
        let status = persisted.status.expect("persisted error status");
        assert_eq!(status.state, MirrorSyncState::Error);
        assert!(status.last_success_at >= Some(first_success_at));
        assert_eq!(status.last_success_at, Some(second_success_at));
        assert_eq!(
            status.pushed_refs.get("main").map(String::as_str),
            Some(second_commit.as_str())
        );
        let last_error = status.last_error.expect("last_error");
        assert!(last_error.contains("[REDACTED]"));
        assert!(!last_error.contains(&token));
        assert!(!last_error.contains(&b64));

        // Verify raw bucket mirror JSON files contain zero secrets.
        for key in ["mirror/github.json", "mirror/status.json"] {
            let content = std::fs::read_to_string(bucket.join(key)).unwrap();
            assert!(!content.contains(&token), "{key} leaked raw token");
            assert!(!content.contains(&b64), "{key} leaked base64 header");
            assert!(!content.contains("PRIVATE KEY"), "{key} leaked private key");
        }

        // Verify HTTP handler maps MirrorPushError to 502 Bad Gateway.
        let app = crate::http::router(Arc::clone(&server));
        let request = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri("/api/mirror/github/sync")
            .body(axum::body::Body::empty())
            .unwrap();
        use tower::ServiceExt as _;
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_text = String::from_utf8_lossy(&body);
        assert!(body_text.contains("[REDACTED]"));
        assert!(!body_text.contains(&token));
        assert!(!body_text.contains(&b64));

        mock_server.abort();
    }
}
