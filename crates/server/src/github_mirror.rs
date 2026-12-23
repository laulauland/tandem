//! GitHub App authentication and one-way Git push mirror worker.
//!
//! Credentials stay strictly in memory and are passed to `git push` only
//! through `GIT_CONFIG_*` environment variables (never in remote URLs, argv,
//! bucket state, or logs).

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use jj_tandem_protocol::forge::{validate_github_owner, GitHubAppSource, GitHubAppStatusResponse};
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_repository::InvalidRequest;
use jj_tandem_storage::guard::{Guard, GuardClosed};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::rsa::KeyPair;
use ring::signature::{KeyPair as _, RSA_PKCS1_SHA256};
use serde::{Deserialize, Serialize};

const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
const DEFAULT_GITHUB_WEB_BASE: &str = "https://github.com";
const GITHUB_API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = concat!("tandem-forge/", env!("CARGO_PKG_VERSION"));
const TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(300);
const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(50 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY_BYTES: usize = 512;
const MANIFEST_STATE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_PENDING_MANIFESTS: usize = 32;
const MAX_APP_NAME_LEN: usize = 34;
const GITHUB_APP_PEM_FILE: &str = "github-app.pem";
const GITHUB_APP_META_FILE: &str = "github-app.json";

/// Error returned when a GitHub API request or `git` subprocess fails.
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

/// Error returned when a manifest setup or disconnect action conflicts with
/// environment-managed GitHub App credentials.
#[derive(Debug, Clone)]
pub struct ManifestConflictError(pub String);

impl std::fmt::Display for ManifestConflictError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ManifestConflictError {}

/// Non-secret metadata persisted at `<state_dir>/github-app.json`.
///
/// Private keys, client secrets, and webhook secrets are never stored here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubAppMetadata {
    pub app_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_installation_id: Option<u64>,
    #[serde(default)]
    pub configured_at: u64,
}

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

/// Reusable GitHub App signer, installation-token cache, and Git runner.
pub struct GitHubAppAuth {
    app_id: u64,
    key_pair: KeyPair,
    default_installation_id: Mutex<Option<u64>>,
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
            .field("default_installation_id", &self.default_installation_id())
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

#[derive(Deserialize)]
struct ManifestConversionResponse {
    id: u64,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    pem: String,
}

impl GitHubAppAuth {
    pub fn from_config(config: GitHubAppConfig) -> Result<Self> {
        let key_pair = parse_rsa_private_key_pem(&config.private_key_pem)?;
        let client = build_http_client()?;
        Ok(Self {
            app_id: config.app_id,
            key_pair,
            default_installation_id: Mutex::new(config.default_installation_id),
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

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn web_base(&self) -> &str {
        &self.web_base
    }

    pub fn default_installation_id(&self) -> Option<u64> {
        *self
            .default_installation_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn set_default_installation_id(&self, id: Option<u64>) {
        *self
            .default_installation_id
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = id;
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
        if let Some(id) = override_id.or_else(|| self.default_installation_id()) {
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

    /// Push materialized refs to the target GitHub repository.
    ///
    /// A forced push replaces only what GitHub had just before it. So a push
    /// that a server started long ago cannot put back an old state.
    pub fn push_refs_sync(
        &self,
        remote: &GitRemote,
        git_dir: &Path,
        refs: &BTreeMap<String, String>,
        force: bool,
    ) -> Result<()> {
        if refs.is_empty() {
            return Ok(());
        }
        let branches: Vec<_> = refs
            .keys()
            .map(|branch| format!("refs/heads/{branch}"))
            .collect();
        let seen = match force {
            true => Some(self.remote_refs(remote, &branches)?),
            false => None,
        };
        self.push_branches(remote, git_dir, &branches, seen.as_ref())
    }

    /// With `seen`, a branch can also go back or aside, but only from the value
    /// in there.
    fn push_branches(
        &self,
        remote: &GitRemote,
        git_dir: &Path,
        branches: &[String],
        seen: Option<&BTreeMap<String, String>>,
    ) -> Result<()> {
        self.run_git("push to", remote, |command, url| {
            command.arg("--git-dir").arg(git_dir).arg("push");
            for branch in branches.iter().filter(|_| seen.is_some()) {
                // Empty: the branch must not exist.
                let id = seen.and_then(|seen| seen.get(branch));
                let id = id.map_or("", String::as_str);
                command.arg(format!("--force-with-lease={branch}:{id}"));
            }
            command.arg(url);
            command.args(branches.iter().map(|branch| format!("{branch}:{branch}")));
        })?;
        Ok(())
    }

    fn remote_refs(
        &self,
        remote: &GitRemote,
        branches: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let listing = self.run_git("ls-remote of", remote, |command, url| {
            command.arg("ls-remote").arg(url).args(branches);
        })?;
        Ok(String::from_utf8_lossy(&listing)
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(id, name)| (name.to_string(), id.to_string()))
            .collect())
    }

    /// Clone a GitHub repository into a bare directory.
    pub fn clone_bare_sync(&self, remote: &GitRemote, dest_bare_dir: &Path) -> Result<()> {
        self.run_git("clone of", remote, |command, url| {
            command.args(["clone", "--bare", "--quiet"]);
            command.arg(url).arg(dest_bare_dir);
        })?;
        Ok(())
    }

    /// Run one git command against GitHub and give its output. The token is
    /// only in the environment, where other users of the host cannot see it.
    fn run_git(
        &self,
        action: &str,
        remote: &GitRemote,
        arguments: impl FnOnce(&mut Command, &str),
    ) -> Result<Vec<u8>> {
        let GitRemote {
            owner,
            repo,
            token,
            guard,
        } = remote;
        let remote_url = format!("{}/{owner}/{repo}.git", self.web_base.trim_end_matches('/'));
        let basic_b64 = BASE64_STANDARD.encode(format!("x-access-token:{token}"));
        let secrets = [*token, basic_b64.as_str()];
        let mut command = Command::new("git");
        arguments(&mut command, &remote_url);
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/bin/true")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("http.{remote_url}.extraHeader"))
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("AUTHORIZATION: basic {basic_b64}"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = output_while_open(&mut command, guard).map_err(|error| {
            mirror_error(format!(
                "git {action} {owner}/{repo} failed: {}",
                redact_secrets(&error.to_string(), &secrets)
            ))
        })?;
        if !output.status.success() {
            let detail = redact_secrets(&format_git_failure(&output), &secrets);
            return Err(mirror_error(format!(
                "git {action} {owner}/{repo} failed: {detail}"
            )));
        }
        Ok(output.stdout)
    }
}

/// A repository on GitHub, with the right to use it.
pub struct GitRemote<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub token: &'a str,
    /// Git runs only while this is open.
    pub guard: &'a Guard,
}

/// Each command that runs reads this lock.
pub(crate) static COMMANDS: RwLock<()> = RwLock::new(());

/// For the tests that measure how long a wait for `COMMANDS` takes.
#[cfg(test)]
pub(crate) static ONE_WAIT: Mutex<()> = Mutex::new(());

/// Wait until no command of this process runs. The guard is closed, so none
/// starts, and each one that runs is killed.
pub(crate) fn wait_for_commands() {
    drop(COMMANDS.write());
}

/// Run a command, but kill it and its children when the guard closes: only the
/// active server may change a remote.
fn output_while_open(command: &mut Command, guard: &Guard) -> std::io::Result<Output> {
    let _running = COMMANDS.read();
    guard.check().map_err(std::io::Error::other)?;
    let mut child = command.process_group(0).spawn()?;
    let pipes = [
        read_to_end(child.stdout.take()),
        read_to_end(child.stderr.take()),
    ];
    let mut outputs = Vec::new();
    while guard.is_open() {
        if let Some(pipe) = pipes.get(outputs.len()) {
            if let Ok(output) = pipe.recv_timeout(Duration::from_millis(100)) {
                outputs.push(output);
            }
        } else if let Some(status) = child.try_wait()? {
            let [stdout, stderr] = [0, 1].map(|pipe| std::mem::take(&mut outputs[pipe]));
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // SAFETY: a signal to the group that this function made. Its leader was not
    // waited for, so no other group has the number.
    unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
    child.wait()?;
    // Do not wait for the end of the output: a helper that left the group can
    // have it open for ever.
    Err(std::io::Error::other(GuardClosed))
}

fn read_to_end(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (done, output) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        // What was read before an error is all that there is.
        let _ = pipe.map(|mut pipe| pipe.read_to_end(&mut bytes));
        let _ = done.send(bytes);
    });
    output
}

#[derive(Clone)]
struct LoadedGitHubApp {
    auth: Arc<GitHubAppAuth>,
    source: GitHubAppSource,
    metadata: GitHubAppMetadata,
}

struct PendingManifest {
    expires_at: Instant,
    #[allow(dead_code)]
    org: Option<String>,
}

/// Hot-swappable server-wide GitHub App credentials slot.
///
/// Credentials supplied via `TANDEM_GITHUB_APP_*` take precedence and cannot
/// be replaced or disconnected through the manifest flow. Manifest-provisioned
/// credentials persist in `<state_dir>/github-app.pem` and
/// `<state_dir>/github-app.json` (both mode `0600`).
pub struct GitHubAppSlot {
    state_dir: PathBuf,
    api_base: String,
    web_base: String,
    loaded: RwLock<Option<LoadedGitHubApp>>,
    disconnect_generation: AtomicU64,
    pending_manifests: Mutex<HashMap<String, PendingManifest>>,
    client: reqwest::Client,
}

impl std::fmt::Debug for GitHubAppSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GitHubAppSlot")
            .field("state_dir", &self.state_dir)
            .field("api_base", &self.api_base)
            .field("web_base", &self.web_base)
            .field("source", &self.source())
            .finish()
    }
}

impl GitHubAppSlot {
    pub fn empty(state_dir: PathBuf) -> Self {
        let (api_base, web_base) = env_github_bases(|name| std::env::var(name).ok());
        Self::with_bases(state_dir, api_base, web_base)
    }

    pub fn from_auth(auth: Arc<GitHubAppAuth>) -> Self {
        let api_base = auth.api_base().to_string();
        let web_base = auth.web_base().to_string();
        let metadata = GitHubAppMetadata {
            app_id: auth.app_id(),
            slug: None,
            name: None,
            html_url: None,
            default_installation_id: auth.default_installation_id(),
            configured_at: now_unix_secs(),
        };
        Self {
            state_dir: PathBuf::new(),
            api_base,
            web_base,
            loaded: RwLock::new(Some(LoadedGitHubApp {
                auth,
                source: GitHubAppSource::Env,
                metadata,
            })),
            disconnect_generation: AtomicU64::new(0),
            pending_manifests: Mutex::new(HashMap::new()),
            client: build_http_client_infallible(),
        }
    }

    pub fn from_env_or_state_dir(state_dir: PathBuf) -> Result<Self> {
        Self::from_lookup_and_state_dir(state_dir, |name| std::env::var(name).ok())
    }

    #[cfg(test)]
    pub(crate) fn for_test(state_dir: PathBuf, api_base: String, web_base: String) -> Self {
        Self::with_bases(state_dir, api_base, web_base)
    }

    fn with_bases(state_dir: PathBuf, api_base: String, web_base: String) -> Self {
        Self {
            state_dir,
            api_base: api_base.trim_end_matches('/').to_string(),
            web_base: web_base.trim_end_matches('/').to_string(),
            loaded: RwLock::new(None),
            disconnect_generation: AtomicU64::new(0),
            pending_manifests: Mutex::new(HashMap::new()),
            client: build_http_client_infallible(),
        }
    }

    fn from_lookup_and_state_dir(
        state_dir: PathBuf,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let (api_base, web_base) = env_github_bases(&lookup);
        let client = build_http_client()?;

        if let Some(config) = GitHubAppConfig::from_lookup(&lookup)? {
            let cfg_api_base = config.api_base.clone();
            let cfg_web_base = config.web_base.clone();
            let app_id = config.app_id;
            let default_installation_id = config.default_installation_id;
            let auth = Arc::new(GitHubAppAuth::from_config(config)?);
            let metadata = GitHubAppMetadata {
                app_id,
                slug: None,
                name: None,
                html_url: None,
                default_installation_id,
                configured_at: now_unix_secs(),
            };
            return Ok(Self {
                state_dir,
                api_base: cfg_api_base,
                web_base: cfg_web_base,
                loaded: RwLock::new(Some(LoadedGitHubApp {
                    auth,
                    source: GitHubAppSource::Env,
                    metadata,
                })),
                disconnect_generation: AtomicU64::new(0),
                pending_manifests: Mutex::new(HashMap::new()),
                client,
            });
        }

        let meta_path = state_dir.join(GITHUB_APP_META_FILE);
        let pem_path = state_dir.join(GITHUB_APP_PEM_FILE);
        let loaded = if meta_path.exists() && pem_path.exists() {
            let meta_bytes = std::fs::read(&meta_path)
                .with_context(|| format!("read GitHub App metadata {}", meta_path.display()))?;
            let metadata: GitHubAppMetadata = serde_json::from_slice(&meta_bytes)
                .with_context(|| format!("decode GitHub App metadata {}", meta_path.display()))?;
            if metadata.app_id == 0 {
                bail!("persisted GitHub App metadata has app_id 0");
            }
            let private_key_pem = std::fs::read_to_string(&pem_path)
                .with_context(|| format!("read GitHub App private key {}", pem_path.display()))?;
            let auth = Arc::new(GitHubAppAuth::from_config(GitHubAppConfig {
                app_id: metadata.app_id,
                private_key_pem,
                default_installation_id: metadata.default_installation_id,
                api_base: api_base.clone(),
                web_base: web_base.clone(),
            })?);
            Some(LoadedGitHubApp {
                auth,
                source: GitHubAppSource::Manifest,
                metadata,
            })
        } else {
            if meta_path.exists() != pem_path.exists() {
                tracing::warn!(
                    state_dir = %state_dir.display(),
                    meta_exists = meta_path.exists(),
                    pem_exists = pem_path.exists(),
                    "incomplete persisted GitHub App state; treating as unconfigured"
                );
            }
            None
        };

        Ok(Self {
            state_dir,
            api_base,
            web_base,
            loaded: RwLock::new(loaded),
            disconnect_generation: AtomicU64::new(0),
            pending_manifests: Mutex::new(HashMap::new()),
            client,
        })
    }

    pub fn current(&self) -> Option<Arc<GitHubAppAuth>> {
        self.loaded
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|entry| Arc::clone(&entry.auth))
    }

    pub fn source(&self) -> GitHubAppSource {
        self.loaded
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map_or(GitHubAppSource::None, |entry| entry.source)
    }

    pub fn status(&self, setup_url: Option<String>) -> GitHubAppStatusResponse {
        let loaded = self
            .loaded
            .read()
            .unwrap_or_else(|error| error.into_inner());
        match loaded.as_ref() {
            Some(entry) => {
                let install_url = entry
                    .metadata
                    .slug
                    .as_deref()
                    .filter(|slug| !slug.is_empty())
                    .map(|slug| format!("{}/apps/{slug}/installations/new", self.web_base));
                GitHubAppStatusResponse {
                    configured: true,
                    source: entry.source,
                    app_id: Some(entry.metadata.app_id),
                    slug: entry.metadata.slug.clone(),
                    name: entry.metadata.name.clone(),
                    html_url: entry.metadata.html_url.clone(),
                    install_url,
                    default_installation_id: entry.auth.default_installation_id(),
                    setup_url,
                }
            }
            None => GitHubAppStatusResponse {
                configured: false,
                source: GitHubAppSource::None,
                app_id: None,
                slug: None,
                name: None,
                html_url: None,
                install_url: None,
                default_installation_id: None,
                setup_url,
            },
        }
    }

    /// Begin a GitHub App manifest registration flow and return `(action_url, manifest_json)`.
    pub fn begin_manifest(
        &self,
        origin: &str,
        org: Option<&str>,
        app_name: Option<&str>,
    ) -> Result<(String, serde_json::Value)> {
        if self.source() == GitHubAppSource::Env {
            return Err(manifest_conflict(
                "GitHub App is configured via TANDEM_GITHUB_APP_ID environment variables; unset them to use manifest setup",
            ));
        }

        let org = org.map(str::trim).filter(|value| !value.is_empty());
        if let Some(org_name) = org {
            validate_github_owner(org_name).map_err(invalid_request)?;
        }

        let mut state_bytes = [0u8; 16];
        SystemRandom::new()
            .fill(&mut state_bytes)
            .map_err(|_| anyhow!("generate GitHub App manifest CSRF state failed"))?;
        let state = to_hex(&state_bytes);

        {
            let mut pending = self
                .pending_manifests
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let now = Instant::now();
            pending.retain(|_, entry| entry.expires_at > now);
            if pending.len() >= MAX_PENDING_MANIFESTS {
                if let Some(oldest_key) = pending
                    .iter()
                    .min_by_key(|(_, entry)| entry.expires_at)
                    .map(|(key, _)| key.clone())
                {
                    pending.remove(&oldest_key);
                }
            }
            pending.insert(
                state.clone(),
                PendingManifest {
                    expires_at: now + MANIFEST_STATE_TTL,
                    org: org.map(str::to_string),
                },
            );
        }

        let origin = origin.trim_end_matches('/');
        let name = sanitize_app_name(app_name);
        let action_url = match org {
            Some(org_name) => format!(
                "{}/organizations/{org_name}/settings/apps/new?state={state}",
                self.web_base
            ),
            None => format!("{}/settings/apps/new?state={state}", self.web_base),
        };
        let manifest = serde_json::json!({
            "name": name,
            "url": origin,
            "redirect_url": format!("{origin}/api/github/callback"),
            "setup_url": format!("{origin}/api/github/installed"),
            "hook_attributes": {
                "url": format!("{origin}/api/github/webhook"),
                "active": false,
            },
            "public": false,
            "default_permissions": {
                "contents": "write",
                "metadata": "read",
            },
            "default_events": [],
        });
        Ok((action_url, manifest))
    }

    /// Exchange a GitHub App manifest callback `code` after verifying and consuming `state`.
    pub async fn complete_manifest_callback(
        &self,
        code: &str,
        state: &str,
    ) -> Result<GitHubAppStatusResponse> {
        if self.source() == GitHubAppSource::Env {
            return Err(manifest_conflict(
                "GitHub App is configured via TANDEM_GITHUB_APP_ID environment variables; unset them to use manifest setup",
            ));
        }

        let code = code.trim();
        if code.is_empty() {
            return Err(invalid_request("manifest callback code is required"));
        }
        if code.len() > 512
            || code.bytes().any(|byte| {
                byte.is_ascii_control()
                    || byte.is_ascii_whitespace()
                    || matches!(byte, b'/' | b'\\' | b'?' | b'#')
            })
        {
            return Err(invalid_request(
                "manifest callback code contains invalid characters",
            ));
        }
        let state = state.trim();
        if state.is_empty() {
            return Err(invalid_request("manifest callback state is required"));
        }

        let start_gen = {
            // Serialize state consumption with disconnect, without holding locks across HTTP.
            let _loaded = self
                .loaded
                .read()
                .unwrap_or_else(|error| error.into_inner());
            let mut pending = self
                .pending_manifests
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let now = Instant::now();
            pending.retain(|_, entry| entry.expires_at > now);
            if pending.remove(state).is_none() {
                return Err(invalid_request(
                    "manifest callback state is invalid, expired, or already used",
                ));
            }
            self.disconnect_generation.load(Ordering::Acquire)
        };

        let url = format!("{}/app-manifests/{code}/conversions", self.api_base);
        let response = self
            .client
            .post(&url)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .send()
            .await
            .map_err(|error| {
                mirror_error(format!(
                    "GitHub App manifest conversion failed: {}",
                    redact_secrets(&error.to_string(), &[code])
                ))
            })?;

        let status = response.status();
        if !status.is_success() {
            let body = read_error_body(response, &[code]).await;
            return Err(mirror_error(format!(
                "GitHub App manifest conversion returned HTTP {status}{body}"
            )));
        }

        let parsed: ManifestConversionResponse = response.json().await.map_err(|_| {
            mirror_error("decode GitHub App manifest conversion response failed".to_string())
        })?;
        if parsed.id == 0 {
            return Err(mirror_error(
                "GitHub App manifest conversion returned app id 0".to_string(),
            ));
        }

        // Validate the PEM before touching disk.
        let auth = Arc::new(
            GitHubAppAuth::from_config(GitHubAppConfig {
                app_id: parsed.id,
                private_key_pem: parsed.pem.clone(),
                default_installation_id: None,
                api_base: self.api_base.clone(),
                web_base: self.web_base.clone(),
            })
            .map_err(|error| {
                mirror_error(format!(
                    "GitHub App manifest conversion returned an invalid private key: {error}"
                ))
            })?,
        );

        let metadata = GitHubAppMetadata {
            app_id: parsed.id,
            slug: parsed.slug,
            name: parsed.name,
            html_url: parsed.html_url,
            default_installation_id: None,
            configured_at: now_unix_secs(),
        };
        let meta_bytes =
            serde_json::to_vec_pretty(&metadata).context("encode GitHub App metadata")?;

        {
            let mut loaded = self
                .loaded
                .write()
                .unwrap_or_else(|error| error.into_inner());
            if self.disconnect_generation.load(Ordering::Acquire) != start_gen {
                return Err(invalid_request(
                    "GitHub App was disconnected while setup was in progress; restart setup",
                ));
            }
            if loaded
                .as_ref()
                .is_some_and(|entry| entry.source == GitHubAppSource::Env)
            {
                return Err(manifest_conflict(
                    "GitHub App is configured via TANDEM_GITHUB_APP_ID environment variables",
                ));
            }
            ensure_private_dir(&self.state_dir)?;
            let pem_path = self.state_dir.join(GITHUB_APP_PEM_FILE);
            let meta_path = self.state_dir.join(GITHUB_APP_META_FILE);
            write_secret_file_atomic(&pem_path, parsed.pem.as_bytes())?;
            if let Err(error) = write_secret_file_atomic(&meta_path, &meta_bytes) {
                let _ = std::fs::remove_file(&pem_path);
                return Err(error);
            }
            *loaded = Some(LoadedGitHubApp {
                auth,
                source: GitHubAppSource::Manifest,
                metadata,
            });
        }

        Ok(self.status(None))
    }

    /// Verify `installation_id` belongs to the configured App via JWT and record it as default.
    pub async fn record_installation(
        &self,
        installation_id: u64,
    ) -> Result<GitHubAppStatusResponse> {
        if installation_id == 0 {
            return Err(invalid_request("installation_id must be greater than 0"));
        }

        let auth = self
            .current()
            .ok_or_else(|| invalid_request("GitHub App is not configured; complete setup first"))?;

        let jwt = auth.mint_jwt()?;
        let url = format!("{}/app/installations/{installation_id}", self.api_base);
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
                    "GitHub App installation verification failed: {}",
                    redact_secrets(&error.to_string(), &[&jwt])
                ))
            })?;

        let status = response.status();
        if !status.is_success() {
            let body = read_error_body(response, &[&jwt]).await;
            return Err(mirror_error(format!(
                "GitHub App installation verification returned HTTP {status}{body}"
            )));
        }

        let parsed: InstallationResponse = response.json().await.map_err(|error| {
            mirror_error(format!(
                "decode GitHub App installation response: {}",
                redact_secrets(&error.to_string(), &[&jwt])
            ))
        })?;
        if parsed.id != installation_id {
            return Err(mirror_error(format!(
                "GitHub App installation verification returned id {}, expected {installation_id}",
                parsed.id
            )));
        }

        {
            let mut loaded = self
                .loaded
                .write()
                .unwrap_or_else(|error| error.into_inner());
            let Some(entry) = loaded.as_mut() else {
                return Err(invalid_request(
                    "GitHub App is not configured; complete setup first",
                ));
            };
            if !Arc::ptr_eq(&entry.auth, &auth) {
                return Err(invalid_request(
                    "GitHub App configuration changed while verifying installation; retry",
                ));
            }
            if entry.source == GitHubAppSource::Manifest {
                let mut updated_meta = entry.metadata.clone();
                updated_meta.default_installation_id = Some(installation_id);
                let meta_bytes = serde_json::to_vec_pretty(&updated_meta)
                    .context("encode GitHub App metadata")?;
                write_secret_file_atomic(&self.state_dir.join(GITHUB_APP_META_FILE), &meta_bytes)?;
                entry.metadata = updated_meta;
            } else {
                entry.metadata.default_installation_id = Some(installation_id);
            }
            entry
                .auth
                .set_default_installation_id(Some(installation_id));
        }

        Ok(self.status(None))
    }

    /// Remove persisted manifest credentials and clear the in-memory App.
    pub fn disconnect(&self) -> Result<bool> {
        let mut loaded = self
            .loaded
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if loaded
            .as_ref()
            .is_some_and(|entry| entry.source == GitHubAppSource::Env)
        {
            return Err(manifest_conflict(
                "GitHub App is configured via TANDEM_GITHUB_APP_ID environment variables; unset them to disconnect",
            ));
        }

        self.disconnect_generation.fetch_add(1, Ordering::AcqRel);
        self.pending_manifests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        for file_name in [GITHUB_APP_PEM_FILE, GITHUB_APP_META_FILE] {
            let path = self.state_dir.join(file_name);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("remove {}", path.display()));
                }
            }
        }
        Ok(loaded.take().is_some())
    }
}

fn env_github_bases(lookup: impl Fn(&str) -> Option<String>) -> (String, String) {
    let non_empty = |name: &str| {
        lookup(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let api_base = non_empty("TANDEM_GITHUB_API_BASE")
        .unwrap_or_else(|| DEFAULT_GITHUB_API_BASE.to_string())
        .trim_end_matches('/')
        .to_string();
    let web_base = non_empty("TANDEM_GITHUB_WEB_BASE")
        .unwrap_or_else(|| DEFAULT_GITHUB_WEB_BASE.to_string())
        .trim_end_matches('/')
        .to_string();
    (api_base, web_base)
}

fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("build GitHub HTTP client")
}

fn build_http_client_infallible() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn sanitize_app_name(raw: Option<&str>) -> String {
    let filtered: String = raw
        .unwrap_or("")
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '-'))
        .collect();
    let truncated: String = filtered.trim().chars().take(MAX_APP_NAME_LEN).collect();
    let cleaned = truncated.trim();
    if cleaned.is_empty() {
        "tandem-forge".to_string()
    } else {
        cleaned.to_string()
    }
}

fn format_git_failure(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    match (stderr.trim(), stdout.trim()) {
        ("", "") => format!("exited with status {}", output.status),
        (err, "") => err.to_string(),
        ("", out) => out.to_string(),
        (err, out) => format!("{err}\n{out}"),
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("create state directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
    }
    Ok(())
}

fn write_secret_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("secret file {} has no parent directory", path.display()))?;
    ensure_private_dir(parent)?;
    let mut nonce = [0u8; 8];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow!("generate temporary file nonce failed"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("secret");
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        to_hex(&nonce)
    ));
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp_path)
            .with_context(|| format!("create temporary file {}", temp_path.display()))?;
        use std::io::Write as _;
        file.write_all(bytes)
            .with_context(|| format!("write temporary file {}", temp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync temporary file {}", temp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("chmod 0600 {}", temp_path.display()))?;
        }
        std::fs::rename(&temp_path, path)
            .with_context(|| format!("atomically replace {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

fn manifest_conflict(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ManifestConflictError(message.into()))
}

fn invalid_request(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(InvalidRequest(message.into()))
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

async fn read_error_body(mut response: reqwest::Response, secrets: &[&str]) -> String {
    // Never truncate an echoed credential before redacting it. Omit oversized
    // diagnostics entirely and keep the HTTP status in the caller's error.
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_ERROR_BODY_BYTES - bytes.len() => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            _ => return String::new(),
        }
    }
    let text = redact_secrets(&String::from_utf8_lossy(&bytes), secrets);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(": {trimmed}")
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
        // OpenSSL 3 emits PKCS#8 unless given `-traditional`; LibreSSL and
        // OpenSSL 1.1 emit PKCS#1 by default and LibreSSL rejects `-traditional`.
        let mut pkcs1_bytes = run_openssl(&["rsa"], Some(&pkcs8_bytes));
        if !pkcs1_bytes
            .windows(b"-----BEGIN RSA PRIVATE KEY-----".len())
            .any(|window| window == b"-----BEGIN RSA PRIVATE KEY-----")
        {
            pkcs1_bytes = run_openssl(&["rsa", "-traditional"], Some(&pkcs8_bytes));
        }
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
            "TANDEM_GITHUB_APP_PRIVATE_KEY_PATH" => {
                Some("/tmp/does-not-exist-tandem-key.pem".to_string())
            }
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

    #[tokio::test]
    async fn error_body_limit_does_not_expose_a_partial_credential() {
        let marker = "boundary-marker";
        let prefix = "x".repeat(MAX_ERROR_BODY_BYTES - 8);
        let response = axum::http::Response::new(format!("{prefix}{marker}"));
        let detail = read_error_body(response.into(), &[marker]).await;
        assert!(!detail.contains("boundary"));
        assert!(detail.len() <= MAX_ERROR_BODY_BYTES + 2);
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
        let expires_at =
            (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3600)).to_string();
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
            [(
                header::CONTENT_TYPE,
                "application/x-git-receive-pack-result",
            )],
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
            .route("/{owner}/{repo_git}/info/refs", get(mock_git_info_refs))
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
        {
            let key = "mirror/github.json";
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

    #[derive(Clone)]
    struct MockManifestState {
        public_key_der: Vec<u8>,
        app_id: u64,
        installation_id: u64,
        pem: String,
        slug: Option<String>,
        base_url: String,
        conversion_hits: Arc<AtomicUsize>,
        install_verify_hits: Arc<AtomicUsize>,
    }

    async fn mock_manifest_conversion(
        State(state): State<MockManifestState>,
        AxumPath(code): AxumPath<String>,
        headers: HeaderMap,
    ) -> Response {
        assert_eq!(code, "valid-manifest-code");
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
        assert!(headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ua| ua.starts_with("tandem-forge/")));
        state.conversion_hits.fetch_add(1, Ordering::AcqRel);
        Json(serde_json::json!({
            "id": state.app_id,
            "slug": state.slug,
            "name": "My Tandem",
            "html_url": format!("{}/apps/my-tandem", state.base_url),
            "pem": state.pem,
            "client_secret": "SECRET_CLIENT_VALUE",
            "webhook_secret": "SECRET_WEBHOOK_VALUE",
        }))
        .into_response()
    }

    async fn mock_get_app_installation(
        State(state): State<MockManifestState>,
        AxumPath(installation_id): AxumPath<u64>,
        headers: HeaderMap,
    ) -> Response {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .expect("Authorization header");
        let jwt = auth.strip_prefix("Bearer ").expect("Bearer JWT");
        verify_jwt(jwt, &state.public_key_der, state.app_id);
        assert_eq!(installation_id, state.installation_id);
        state.install_verify_hits.fetch_add(1, Ordering::AcqRel);
        Json(serde_json::json!({ "id": installation_id })).into_response()
    }

    #[tokio::test]
    async fn disconnect_invalidates_in_flight_manifest_conversion() {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let (pem, _) = generate_rsa_pems();
        let (started, mut requests) = tokio::sync::mpsc::channel(1);
        let router = Router::new().route(
            "/app-manifests/{code}/conversions",
            post(move || {
                let started = started.clone();
                let pem = pem.clone();
                async move {
                    let (release, wait) = tokio::sync::oneshot::channel();
                    started.send(release).await.unwrap();
                    wait.await.unwrap();
                    Json(serde_json::json!({"id": 123, "pem": pem}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let slot = GitHubAppSlot::with_bases(state_dir.clone(), base_url.clone(), base_url);
        let (action, _) = slot
            .begin_manifest("https://forge.ts.net", None, None)
            .unwrap();
        let state = action.split_once("state=").unwrap().1;
        let conversion = slot.complete_manifest_callback("valid-code", state);
        tokio::pin!(conversion);
        let release = tokio::select! {
            result = &mut conversion => panic!("conversion returned before disconnect: {result:?}"),
            request = requests.recv() => request.unwrap(),
        };
        assert!(!slot.disconnect().unwrap());
        release.send(()).unwrap();
        assert!(conversion
            .await
            .unwrap_err()
            .to_string()
            .contains("disconnected"));
        assert!(!slot.status(None).configured);
        assert!(!state_dir.join(GITHUB_APP_PEM_FILE).exists());
        assert!(!state_dir.join(GITHUB_APP_META_FILE).exists());
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn manifest_lifecycle_persists_0600_files_verifies_installation_reloads_and_disconnects()
    {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let (pkcs8_pem, _) = generate_rsa_pems();
        let key_pair = parse_rsa_private_key_pem(&pkcs8_pem).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());

        let mock_state = MockManifestState {
            public_key_der: key_pair.public_key().as_ref().to_vec(),
            app_id: 8844,
            installation_id: 9911,
            pem: pkcs8_pem,
            slug: Some("my-tandem".to_string()),
            base_url: base_url.clone(),
            conversion_hits: Arc::new(AtomicUsize::new(0)),
            install_verify_hits: Arc::new(AtomicUsize::new(0)),
        };
        let mock_router = Router::new()
            .route(
                "/app-manifests/{code}/conversions",
                post(mock_manifest_conversion),
            )
            .route(
                "/app/installations/{installation_id}",
                get(mock_get_app_installation),
            )
            .with_state(mock_state.clone());
        let mock_server = tokio::spawn(async move {
            axum::serve(listener, mock_router).await.unwrap();
        });

        let slot = GitHubAppSlot::with_bases(state_dir.clone(), base_url.clone(), base_url.clone());
        assert_eq!(slot.source(), GitHubAppSource::None);
        assert!(slot.current().is_none());

        // Invalid org rejected.
        let err = slot
            .begin_manifest("https://forge.ts.net", Some("bad--org"), None)
            .unwrap_err();
        assert!(err.downcast_ref::<InvalidRequest>().is_some());

        // Sanitization and org action URL.
        let (action_url, manifest) = slot
            .begin_manifest(
                "https://forge.ts.net/",
                Some("acme"),
                Some("  My!App@Name-With-More-Than-Thirty-Four-Chars  "),
            )
            .unwrap();
        assert!(action_url.starts_with(&format!(
            "{base_url}/organizations/acme/settings/apps/new?state="
        )));
        let state = action_url.split("state=").nth(1).unwrap().to_string();
        assert_eq!(state.len(), 32);
        let name = manifest["name"].as_str().unwrap();
        assert!(name.len() <= 34);
        assert!(name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-')));
        assert_eq!(manifest["url"], "https://forge.ts.net");
        assert_eq!(
            manifest["redirect_url"],
            "https://forge.ts.net/api/github/callback"
        );
        assert_eq!(
            manifest["setup_url"],
            "https://forge.ts.net/api/github/installed"
        );
        assert_eq!(
            manifest["hook_attributes"]["url"],
            "https://forge.ts.net/api/github/webhook"
        );
        assert_eq!(manifest["hook_attributes"]["active"], false);
        assert_eq!(manifest["public"], false);
        assert_eq!(manifest["default_permissions"]["contents"], "write");
        assert_eq!(manifest["default_permissions"]["metadata"], "read");
        assert_eq!(manifest["default_events"], serde_json::json!([]));

        // Unknown state rejected.
        let err = slot
            .complete_manifest_callback("valid-manifest-code", "00000000000000000000000000000000")
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<InvalidRequest>().is_some());
        assert_eq!(mock_state.conversion_hits.load(Ordering::Acquire), 0);

        // Fallback name when sanitized empty.
        let (plain_action, plain_manifest) = slot
            .begin_manifest("https://forge.ts.net", None, Some("!!!"))
            .unwrap();
        assert!(plain_action.starts_with(&format!("{base_url}/settings/apps/new?state=")));
        assert_eq!(plain_manifest["name"], "tandem-forge");

        // Complete callback succeeds and hot-reloads slot.
        let status = slot
            .complete_manifest_callback("valid-manifest-code", &state)
            .await
            .unwrap();
        assert!(status.configured);
        assert_eq!(status.source, GitHubAppSource::Manifest);
        assert_eq!(status.app_id, Some(8844));
        assert_eq!(status.slug.as_deref(), Some("my-tandem"));
        assert_eq!(status.name.as_deref(), Some("My Tandem"));
        assert_eq!(
            status.install_url.as_deref(),
            Some(format!("{base_url}/apps/my-tandem/installations/new").as_str())
        );
        assert_eq!(status.default_installation_id, None);
        assert!(slot.current().is_some());
        assert_eq!(mock_state.conversion_hits.load(Ordering::Acquire), 1);

        // Reusing CSRF state fails with InvalidRequest.
        let err = slot
            .complete_manifest_callback("valid-manifest-code", &state)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<InvalidRequest>().is_some());
        assert_eq!(mock_state.conversion_hits.load(Ordering::Acquire), 1);

        // Verify persisted files exist with mode 0600 (state_dir 0700) and zero leaked secrets in JSON.
        let pem_path = state_dir.join(GITHUB_APP_PEM_FILE);
        let meta_path = state_dir.join(GITHUB_APP_META_FILE);
        assert!(pem_path.exists());
        assert!(meta_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&pem_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&meta_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let meta_text = std::fs::read_to_string(&meta_path).unwrap();
        for forbidden in [
            "PRIVATE KEY",
            "\"pem\"",
            "SECRET_CLIENT_VALUE",
            "SECRET_WEBHOOK_VALUE",
            "client_secret",
            "webhook_secret",
        ] {
            assert!(
                !meta_text.contains(forbidden),
                "github-app.json must not contain {forbidden}"
            );
        }

        // Verify installation via JWT and persist default_installation_id.
        let installed = slot.record_installation(9911).await.unwrap();
        assert_eq!(installed.default_installation_id, Some(9911));
        assert_eq!(
            slot.current().unwrap().default_installation_id(),
            Some(9911)
        );
        assert_eq!(mock_state.install_verify_hits.load(Ordering::Acquire), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&meta_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Reload in a fresh slot from state_dir.
        let reloaded =
            GitHubAppSlot::from_lookup_and_state_dir(state_dir.clone(), |key| match key {
                "TANDEM_GITHUB_API_BASE" => Some(base_url.clone()),
                "TANDEM_GITHUB_WEB_BASE" => Some(base_url.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(reloaded.source(), GitHubAppSource::Manifest);
        let reloaded_status = reloaded.status(Some("https://forge.ts.net/api/github/setup".into()));
        assert!(reloaded_status.configured);
        assert_eq!(reloaded_status.app_id, Some(8844));
        assert_eq!(reloaded_status.slug.as_deref(), Some("my-tandem"));
        assert_eq!(reloaded_status.default_installation_id, Some(9911));
        let jwt = reloaded.current().unwrap().mint_jwt().unwrap();
        verify_jwt(&jwt, &mock_state.public_key_der, 8844);

        let (pending, _) = reloaded
            .begin_manifest("https://forge.ts.net", None, None)
            .unwrap();
        let pending_state = pending.split_once("state=").unwrap().1;

        // Disconnect removes persisted files and clears memory.
        assert!(reloaded.disconnect().unwrap());
        assert_eq!(reloaded.source(), GitHubAppSource::None);
        assert!(reloaded.current().is_none());
        assert!(!pem_path.exists());
        assert!(!meta_path.exists());
        assert!(!reloaded.disconnect().unwrap());

        let error = reloaded
            .complete_manifest_callback("valid-manifest-code", pending_state)
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<InvalidRequest>().is_some());
        assert_eq!(mock_state.conversion_hits.load(Ordering::Acquire), 1);

        mock_server.abort();
    }

    #[tokio::test]
    async fn manifest_conflicts_with_env_source_and_rejects_bad_pem() {
        let (pkcs8_pem, _) = generate_rsa_pems();
        let auth = Arc::new(
            GitHubAppAuth::from_config(GitHubAppConfig {
                app_id: 1001,
                private_key_pem: pkcs8_pem,
                default_installation_id: None,
                api_base: "http://127.0.0.1:1".to_string(),
                web_base: "http://127.0.0.1:1".to_string(),
            })
            .unwrap(),
        );
        let env_slot = GitHubAppSlot::from_auth(auth);
        assert_eq!(env_slot.source(), GitHubAppSource::Env);
        assert!(env_slot
            .begin_manifest("https://forge.ts.net", None, None)
            .unwrap_err()
            .downcast_ref::<ManifestConflictError>()
            .is_some());
        assert!(env_slot
            .complete_manifest_callback("code", "state")
            .await
            .unwrap_err()
            .downcast_ref::<ManifestConflictError>()
            .is_some());
        assert!(env_slot
            .disconnect()
            .unwrap_err()
            .downcast_ref::<ManifestConflictError>()
            .is_some());

        // Invalid PEM from conversion API must fail before writing disk.
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("bad-pem-state");
        let bad_router = Router::new().route(
            "/app-manifests/{code}/conversions",
            post(|| async {
                Json(serde_json::json!({
                    "id": 2002,
                    "slug": "bad-app",
                    "name": "Bad App",
                    "pem": "not a valid rsa key"
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, bad_router).await.unwrap();
        });
        let slot = GitHubAppSlot::with_bases(state_dir.clone(), base_url.clone(), base_url);
        let (action, _) = slot
            .begin_manifest("https://forge.ts.net", None, None)
            .unwrap();
        let state = action.split("state=").nth(1).unwrap();
        let err = slot
            .complete_manifest_callback("bad-code", state)
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<MirrorPushError>().is_some());
        assert!(!state_dir.join(GITHUB_APP_PEM_FILE).exists());
        assert!(!state_dir.join(GITHUB_APP_META_FILE).exists());
        assert!(slot.current().is_none());
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clone_bare_sync_redacts_token_and_base64_on_failure() {
        let token = "ghs_clone_secret_token_xyz";
        let b64 = BASE64_STANDARD.encode(format!("x-access-token:{token}"));
        let b64_clone = b64.clone();
        let mock_router = Router::new().route(
            "/{owner}/{repo_git}/info/refs",
            get(move || {
                let b64_inner = b64_clone.clone();
                async move {
                    (
                        StatusCode::FORBIDDEN,
                        format!("remote denied token={token} auth={b64_inner}"),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, mock_router).await.unwrap();
        });

        let (pkcs8_pem, _) = generate_rsa_pems();
        let auth = Arc::new(
            GitHubAppAuth::from_config(GitHubAppConfig {
                app_id: 3003,
                private_key_pem: pkcs8_pem,
                default_installation_id: Some(7),
                api_base: base_url.clone(),
                web_base: base_url,
            })
            .unwrap(),
        );
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("cloned.git");
        let err = tokio::task::spawn_blocking(move || {
            auth.clone_bare_sync(&remote("acme", "demo", token), &dest)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(err.downcast_ref::<MirrorPushError>().is_some());
        let message = format!("{err:#}");
        assert!(message.contains("[REDACTED]"));
        assert!(!message.contains(token));
        assert!(!message.contains(&b64));
        server.abort();
    }

    fn remote<'a>(owner: &'a str, repo: &'a str, token: &'a str) -> GitRemote<'a> {
        static OPEN: std::sync::LazyLock<Guard> = std::sync::LazyLock::new(Guard::default);
        GitRemote {
            owner,
            repo,
            token,
            guard: &OPEN,
        }
    }

    /// The children of the command hold its output open, as those of Git do.
    #[test]
    fn a_closed_guard_ends_a_command_and_its_children() {
        let _one = ONE_WAIT.lock();
        let guard = Guard::closed();
        let command = |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script]).stdout(Stdio::piped());
            command
        };
        let dir = tempfile::tempdir().unwrap();
        let late = dir.path().join("late");
        let write_late = format!("(sleep 2; touch {}) & wait", late.display());
        output_while_open(&mut command(&format!("touch {}", late.display())), &guard).unwrap_err();
        assert!(!late.exists(), "a closed guard starts nothing");

        guard.set(Some(
            jj_tandem_storage::guard::now() + Duration::from_secs(60),
        ));
        let output = output_while_open(&mut command("echo done"), &guard).unwrap();
        assert_eq!(output.stdout, b"done\n");

        guard.set(Some(
            jj_tandem_storage::guard::now() + Duration::from_millis(300),
        ));
        let started = Instant::now();
        let error = output_while_open(&mut command(&write_late), &guard).unwrap_err();
        assert!(error.to_string().contains("does not hold the lease"));
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(2500));
        assert!(!late.exists(), "the child of the command is still alive");
    }

    /// A helper in a session of its own keeps the output open. It says when it
    /// has left the group, and it ends when the test closes the socket.
    #[test]
    fn a_restart_does_not_wait_for_a_helper_that_left_the_group() {
        const SCRIPT: &str = r#"
import os, socket, sys
if os.fork():
    os.wait()
else:
    os.setsid()
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(20)
    s.connect(sys.argv[1])
    s.recv(1)
"#;
        let _one = ONE_WAIT.lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let guard = Guard::closed();
        guard.set(Some(Duration::MAX));
        let open = guard.clone();
        let mut command = Command::new("python3");
        command.args(["-c", SCRIPT]).arg(path);
        command.stdout(Stdio::piped());
        let running = std::thread::spawn(move || output_while_open(&mut command, &open));
        let (helper, _) = listener.accept().unwrap();

        guard.set(None);
        let started = Instant::now();
        assert!(running.join().unwrap().is_err());
        wait_for_commands();
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(helper);
    }

    #[test]
    fn a_restart_waits_for_the_end_of_each_command() {
        let _one = ONE_WAIT.lock();
        let guard = Guard::closed();
        guard.set(Some(Duration::MAX));
        let (dir, open) = (tempfile::tempdir().unwrap(), guard.clone());
        let work = dir.path().join("work");
        let script = "while :; do echo >> \"$1\"; sleep 0.01; done & wait";
        let mut command = Command::new("sh");
        command.args(["-c", script, "sh"]).arg(&work);
        command.stdout(Stdio::piped());
        let running = std::thread::spawn(move || output_while_open(&mut command, &open));
        while !work.exists() {
            assert!(!running.is_finished());
            std::thread::sleep(Duration::from_millis(5));
        }
        guard.set(None);
        wait_for_commands();
        let done = std::fs::read(&work).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(std::fs::read(&work).unwrap(), done, "it still works");
        assert!(running.join().unwrap().is_err());
    }

    /// The server can stop for any time between the look at GitHub and the push.
    #[test]
    fn a_late_forced_push_does_not_put_back_an_old_state() {
        let dir = tempfile::tempdir().unwrap();
        let git = |arguments: &[&str]| {
            let output = Command::new("git")
                .current_dir(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "--bare", "--quiet", "acme/app.git"]);
        git(&["init", "--bare", "--quiet", "mine.git"]);
        let tree = git(&["-C", "mine.git", "hash-object", "-wt", "tree", "/dev/null"]);
        let mut commits = ["old", "foreign", "new"]
            .map(|message| git(&["-C", "mine.git", "commit-tree", &tree, "-m", message]));
        let set = |commit: &str| {
            git(&["-C", "mine.git", "update-ref", "refs/heads/main", commit]);
        };
        let published = || git(&["-C", "acme/app.git", "rev-parse", "refs/heads/main"]);
        let app = GitHubAppAuth::from_config(GitHubAppConfig {
            app_id: 1,
            private_key_pem: generate_rsa_pems().0,
            default_installation_id: None,
            api_base: String::new(),
            web_base: format!("file://{}", dir.path().display()),
        })
        .unwrap();
        let mine = dir.path().join("mine.git");
        let [old, foreign, new] = &mut commits;
        let refs = BTreeMap::from([("main".to_string(), old.clone())]);
        let app_repo = remote("acme", "app", "token");
        let push = |force| app.push_refs_sync(&app_repo, &mine, &refs, force);

        // A forced push creates a branch, and replaces what somebody else did.
        for commit in [&*foreign, &*old] {
            set(commit);
            push(true).unwrap();
            assert_eq!(published(), *commit);
        }
        let branches = ["refs/heads/main".to_string()];
        let seen = app.remote_refs(&app_repo, &branches).unwrap();
        set(new);
        assert!(push(false).is_err(), "it is not a child of the old one");
        push(true).unwrap();

        set(old);
        let late = app.push_branches(&app_repo, &mine, &branches, Some(&seen));
        assert!(late.is_err());
        assert_eq!(published(), *new);
    }
}
