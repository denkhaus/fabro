use std::process::Command as StdCommand;

use anyhow::{Context as _, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use fabro_redact::DisplaySafeUrl;
use fabro_static::EnvVars;
use fabro_types::PullRequestGithubDetail;
use fabro_types::settings::run::MergeStrategy;
use serde::Deserialize;
use tokio::process::Command;

use crate::token_source::SecretString;

pub mod access;
pub mod identity;
pub mod pull_request_forge;
pub mod token_source;
pub mod work_tracker;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
pub(crate) mod tests_mock;

pub use access::GitHubRepositoryAccess;
pub use identity::GitHubAccountIdentity;

pub const GITHUB_API_BASE_URL: &str = "https://api.github.com";

/// Git config key that routes github.com HTTPS credentials through
/// [`GITHUB_CREDENTIAL_HELPER`].
pub const GITHUB_CREDENTIAL_HELPER_KEY: &str = "credential.https://github.com.helper";

/// Secret-free git credential helper: reads `$GITHUB_TOKEN` from the
/// invoking git process's environment at invocation time, so the token never
/// lands in git configuration, argv, or rendered errors. Non-`get`
/// operations (`store`, `erase`) are ignored. The one definition shared by
/// the runtime git bridge, server preflight probes, and the live contract
/// test, so the probes always exercise exactly what the bridge configures.
pub const GITHUB_CREDENTIAL_HELPER: &str = r#"!f() { if [ "$1" = get ]; then echo username=x-access-token; echo "password=$GITHUB_TOKEN"; fi; }; f"#;

/// The `git` command builders the probe environment applies to: the
/// credential helper rides the environment of a std command (blocking
/// subprocess work, e.g. the delete door's branch cascade) exactly as it
/// rides a tokio command's (the publish push). One contract, two builders.
pub trait GitCommandEnv {
    fn set_git_env(&mut self, key: &str, value: &str) -> &mut Self;
}

impl GitCommandEnv for StdCommand {
    fn set_git_env(&mut self, key: &str, value: &str) -> &mut Self {
        self.env(key, value)
    }
}

impl GitCommandEnv for Command {
    fn set_git_env(&mut self, key: &str, value: &str) -> &mut Self {
        self.env(key, value)
    }
}

/// Configure a `git` invocation to authenticate to github.com through
/// [`GITHUB_CREDENTIAL_HELPER`] with `token`, isolated from user/system git
/// configuration and terminal prompts. The token is passed only through the
/// child process environment.
pub fn apply_probe_git_env<C: GitCommandEnv>(command: &mut C, token: &str) {
    command
        .set_git_env("GIT_TERMINAL_PROMPT", "0")
        .set_git_env("GIT_CONFIG_NOSYSTEM", "1")
        .set_git_env("GIT_CONFIG_GLOBAL", "/dev/null")
        .set_git_env(EnvVars::GITHUB_TOKEN, token)
        .set_git_env("GIT_CONFIG_COUNT", "1")
        .set_git_env("GIT_CONFIG_KEY_0", GITHUB_CREDENTIAL_HELPER_KEY)
        .set_git_env("GIT_CONFIG_VALUE_0", GITHUB_CREDENTIAL_HELPER);
}

/// Returns the GitHub API base URL, allowing override via `GITHUB_BASE_URL` env
/// var.
#[expect(
    clippy::disallowed_methods,
    reason = "GitHub API client exposes a documented process-env base URL override."
)]
pub fn github_api_base_url() -> String {
    std::env::var(EnvVars::GITHUB_BASE_URL).unwrap_or_else(|_| GITHUB_API_BASE_URL.to_string())
}

/// Bundle of GitHub credentials and the API base URL, threaded through every
/// authenticated GitHub call. Lets call sites pass one parameter instead of
/// two, and keeps the auth/endpoint pair from drifting apart.
#[derive(Debug, Clone)]
pub struct GitHubContext<'a> {
    creds:       &'a GitHubCredentials,
    base_url:    &'a str,
    http_client: Option<fabro_http::HttpClient>,
}

impl<'a> GitHubContext<'a> {
    pub fn new(creds: &'a GitHubCredentials, base_url: &'a str) -> Self {
        Self {
            creds,
            base_url,
            http_client: None,
        }
    }

    pub fn with_http_client(
        creds: &'a GitHubCredentials,
        base_url: &'a str,
        http_client: fabro_http::HttpClient,
    ) -> Self {
        Self {
            creds,
            base_url,
            http_client: Some(http_client),
        }
    }

    fn http_client(&self) -> anyhow::Result<fabro_http::HttpClient> {
        self.http_client.clone().map_or_else(http_client, Ok)
    }
}

/// Structured pull-request creation failure so callers can separate
/// retryable transport/5xx conditions from deterministic 4xx answers and
/// attach scope remediation (fabro-67e5).
#[derive(Debug, thiserror::Error)]
pub enum CreatePullRequestError {
    /// Installation-token minting failed before any REST call.
    #[error("failed to mint installation token: {0:#}")]
    Token(#[source] anyhow::Error),
    /// Constructing the HTTP client failed — a configuration problem, not a
    /// transient network condition; deterministic.
    #[error("HTTP client setup failed: {0:#}")]
    Client(#[source] anyhow::Error),
    /// The HTTP request itself failed (network error or timeout) — retryable.
    #[error("pull request request failed: {0:#}")]
    Transport(#[source] anyhow::Error),
    /// GitHub answered with a non-2xx status; classify by `status`.
    #[error("GitHub returned status {status} creating the pull request: {body}")]
    Status { status: u16, body: String },
    /// GitHub refused the call for rate-limit reasons — a 429, or a 403
    /// whose body or headers name an exhausted quota (denkhaus/work#1332).
    /// Transient: worth a bounded retry after a wait, never a scope hint.
    #[error("GitHub rate limit hit (status {status}): {body}")]
    RateLimited {
        status:           u16,
        body:             String,
        retry_after_secs: Option<u64>,
    },
    /// A 2xx response could not be parsed.
    #[error("failed to parse pull request response: {0:#}")]
    Parse(#[source] anyhow::Error),
}

impl CreatePullRequestError {
    /// Transport failures and 5xx answers are worth one bounded retry;
    /// everything else repeats identically.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) | Self::RateLimited { .. } => true,
            Self::Status { status, .. } => *status >= 500,
            Self::Token(_) | Self::Client(_) | Self::Parse(_) => false,
        }
    }

    /// Seconds GitHub asked the caller to wait before the next attempt,
    /// when the rate-limit answer carried a `Retry-After` hint
    /// (denkhaus/work#1332).
    #[must_use]
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }

    /// The terminal-failure class for records (denkhaus/work#1332):
    /// `"rate"` (quota exhaustion), `"scope"` (token lacks the
    /// permission), or `"other"` (transport/service/parse).
    #[must_use]
    pub fn failure_class(&self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "rate",
            Self::Status {
                status: 401 | 403 | 404,
                ..
            } => "scope",
            _ => "other",
        }
    }

    /// Remediation for deterministic REST rejections, mirroring the
    /// preflight probe's status mapping (fabro-67e5): a git push covers
    /// contents, pull-request creation needs the REST pull-requests scope.
    #[must_use]
    pub fn scope_hint(&self) -> Option<String> {
        match self {
            Self::Status { status: 401, .. } => {
                Some("401 Unauthorized — token invalid for API use".to_string())
            }
            Self::Status { status: 403, .. } => Some(
                "403 Forbidden — token lacks the scope for this API call (check the \
                 pull-requests permission of the token or installation)"
                    .to_string(),
            ),
            Self::Status { status: 404, .. } => Some(
                "404 Not Found — token cannot see this repository via the API (missing \
                 metadata/read scope or wrong repository)"
                    .to_string(),
            ),
            _ => None,
        }
    }
}

/// Errors returned by pull-request endpoints. Callers branch on `NotFound` to
/// distinguish a missing PR from any other failure, and on `Conflict` to
/// distinguish an unresolvable update-branch conflict from generic errors.
#[derive(Debug, thiserror::Error)]
pub enum PullRequestApiError {
    #[error("Pull request #{number} not found in {owner}/{repo}")]
    NotFound {
        owner:  String,
        repo:   String,
        number: u64,
    },
    /// The pull-request API refused a write because head and base
    /// conflict in a way GitHub will not auto-resolve (update-branch:
    /// HTTP 422 or 409; merge: HTTP 409 or 405-not-mergeable).
    /// Deliberately distinct from `Other` so callers keep the PR open
    /// and route on the TYPED signal (fabro-94e8; the merger's
    /// park-on-conflict, fabro #1117).
    #[error("Pull request #{number} conflict (status {status}): {body}")]
    Conflict {
        number: u64,
        status: u16,
        body:   String,
    },
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

fn http_client() -> anyhow::Result<fabro_http::HttpClient> {
    fabro_http::http_client().map_err(Into::into)
}

/// Owner information for a GitHub App.
#[derive(Debug, Clone, Deserialize)]
pub struct AppOwner {
    pub login: String,
}

/// Information about a GitHub App from the authenticated `/app` endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct AppInfo {
    pub slug:  String,
    pub owner: AppOwner,
}

/// Credentials for authenticating as a GitHub App.
///
/// Hand-written [`Debug`](std::fmt::Debug), not derived
/// (denkhaus/work#1043 finding 6): a derived one renders the raw
/// private key — one `{:?}` away from a log leak. Every other field
/// stays visible.
#[derive(Clone)]
pub struct GitHubAppCredentials {
    pub app_id:          String,
    pub private_key_pem: String,
    pub slug:            Option<String>,
}

impl std::fmt::Debug for GitHubAppCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubAppCredentials")
            .field("app_id", &self.app_id)
            .field("private_key_pem", &"<redacted>")
            .field("slug", &self.slug)
            .finish()
    }
}

impl GitHubAppCredentials {
    #[expect(
        clippy::disallowed_methods,
        reason = "GitHub App credentials support a documented private-key env source."
    )]
    pub fn private_key_from_env() -> Result<Option<String>, String> {
        let Ok(raw) = std::env::var(EnvVars::GITHUB_APP_PRIVATE_KEY) else {
            return Ok(None);
        };
        decode_pem_env(EnvVars::GITHUB_APP_PRIVATE_KEY, &raw).map(Some)
    }

    pub fn from_env(app_id: Option<&str>) -> Result<Option<Self>, String> {
        Self::from_env_with_slug(app_id, None)
    }

    pub fn from_env_with_slug(
        app_id: Option<&str>,
        slug: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let Some(app_id) = app_id else {
            return Ok(None);
        };
        let Some(private_key_pem) = Self::private_key_from_env()? else {
            return Ok(None);
        };
        Ok(Some(Self {
            app_id: app_id.to_string(),
            private_key_pem,
            slug: slug
                .map(str::trim)
                .filter(|slug| !slug.is_empty())
                .map(str::to_string),
        }))
    }

    pub fn installation_url(&self, owner: &str) -> Option<String> {
        self.slug.as_ref().map(|slug| {
            format!("https://github.com/organizations/{owner}/settings/apps/{slug}/installations")
        })
    }

    pub async fn mint_installation_token(
        &self,
        client: &impl HttpClient,
        owner: &str,
        repo: &str,
        base_url: &str,
        permissions: serde_json::Value,
        install_url: Option<&str>,
    ) -> anyhow::Result<InstallationToken> {
        self.mint_installation_token_for_repositories(
            client,
            owner,
            &[repo.to_string()],
            base_url,
            permissions,
            install_url,
        )
        .await
    }

    /// Mint one installation token scoped to every repository in
    /// `repository_names` (names within `owner`'s installation, primary
    /// first) with the shared `permissions`.
    pub async fn mint_installation_token_for_repositories(
        &self,
        client: &impl HttpClient,
        owner: &str,
        repository_names: &[String],
        base_url: &str,
        permissions: serde_json::Value,
        install_url: Option<&str>,
    ) -> anyhow::Result<InstallationToken> {
        let jwt = sign_app_jwt(&self.app_id, &self.private_key_pem)?;
        let default_install_url = self.installation_url(owner);
        let install_url = install_url.or(default_install_url.as_deref());
        mint_installation_token_with_jwt(
            client,
            &jwt,
            owner,
            repository_names,
            base_url,
            permissions,
            install_url,
        )
        .await
    }
}

#[derive(Clone, Debug)]
pub struct InstallationToken {
    pub token:      String,
    pub expires_at: DateTime<Utc>,
}

impl InstallationToken {
    pub fn near_expiry(&self, threshold: std::time::Duration) -> bool {
        let threshold = chrono::Duration::from_std(threshold).unwrap_or(chrono::Duration::MAX);
        self.expires_at <= Utc::now() + threshold
    }

    pub fn valid_token(&self) -> anyhow::Result<&str> {
        if self.expires_at <= Utc::now() {
            bail!(
                "GitHub installation access token expired at {}",
                self.expires_at
            );
        }
        Ok(&self.token)
    }
}

#[derive(Clone, Debug)]
pub enum GitHubCredentials {
    App(GitHubAppCredentials),
    Pat(String),
    Installation(InstallationToken),
}

impl GitHubCredentials {
    /// Whether resolving these credentials mints a new installation token.
    #[must_use]
    pub fn mints_installation_token(&self) -> bool {
        matches!(self, Self::App(_))
    }

    pub fn from_env(app_id: Option<&str>) -> Result<Option<Self>, String> {
        Ok(GitHubAppCredentials::from_env(app_id)?.map(Self::App))
    }

    pub fn from_env_with_slug(
        app_id: Option<&str>,
        slug: Option<&str>,
    ) -> Result<Option<Self>, String> {
        Ok(GitHubAppCredentials::from_env_with_slug(app_id, slug)?.map(Self::App))
    }

    pub async fn resolve_bearer_token(
        &self,
        client: &impl HttpClient,
        owner: &str,
        repo: &str,
        base_url: &str,
        permissions: serde_json::Value,
    ) -> anyhow::Result<String> {
        match self {
            Self::App(creds) => {
                let install_url = creds.installation_url(owner);
                creds
                    .mint_installation_token(
                        client,
                        owner,
                        repo,
                        base_url,
                        permissions,
                        install_url.as_deref(),
                    )
                    .await
                    .map(|token| token.token)
            }
            Self::Pat(token) => Ok(token.clone()),
            Self::Installation(token) => token.valid_token().map(str::to_owned),
        }
    }
}

pub fn validate_static_github_token(token: &str) -> anyhow::Result<()> {
    if token.starts_with("ghs_") {
        bail!(
            "GitHub installation access token (ghs_*) cannot be configured as a static token \
             because it expires quickly; use a PAT or GitHub App credentials instead"
        );
    }
    Ok(())
}

pub async fn gh_auth_token() -> anyhow::Result<String> {
    let output = Command::new("gh")
        .args(["auth", "token"])
        .output()
        .await
        .context("Failed to run `gh auth token`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let message = if stderr.is_empty() {
            format!("`gh auth token` exited with status {}", output.status)
        } else {
            stderr
        };
        bail!("Failed to get GitHub CLI token: {message}");
    }

    let token =
        String::from_utf8(output.stdout).context("`gh auth token` returned invalid UTF-8")?;
    let token = token.trim().to_string();
    if token.is_empty() {
        bail!("`gh auth token` returned an empty token");
    }
    Ok(token)
}

fn decode_pem_env(name: &str, raw: &str) -> Result<String, String> {
    if raw.starts_with("-----") {
        return Ok(raw.to_string());
    }
    let pem_bytes = STANDARD
        .decode(raw)
        .map_err(|err| format!("{name} is not valid PEM or base64: {err}"))?;
    String::from_utf8(pem_bytes)
        .map_err(|err| format!("{name} base64 decoded to invalid UTF-8: {err}"))
}

/// HTTP method used in GitHub API calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

/// A minimal HTTP response for testability.
pub struct HttpResponse {
    pub status: u16,
    body:       String,
    headers:    Vec<(String, String)>,
}

impl HttpResponse {
    pub fn new(status: u16, body: String) -> Self {
        Self {
            status,
            body,
            headers: Vec::new(),
        }
    }

    /// Build a response carrying response headers, preserving their order
    /// (rate-limit classification reads `Retry-After` and
    /// `x-ratelimit-remaining`; denkhaus/work#1332).
    pub fn with_headers(status: u16, body: String, headers: Vec<(String, String)>) -> Self {
        Self {
            status,
            body,
            headers,
        }
    }

    /// First value of a response header, ASCII-case-insensitive.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json<T: for<'de> Deserialize<'de>>(&self) -> anyhow::Result<T> {
        serde_json::from_str(&self.body).context("Failed to parse response")
    }

    pub fn text(&self) -> &str {
        &self.body
    }
}

/// Abstract HTTP client for GitHub API calls.
///
/// Implemented for `fabro_http::HttpClient` in production; tests use a mock
/// to avoid TCP/process overhead.
pub trait HttpClient: Send + Sync {
    fn request(
        &self,
        method: HttpMethod,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&serde_json::Value>,
    ) -> impl std::future::Future<Output = anyhow::Result<HttpResponse>> + Send;
}

impl HttpClient for fabro_http::HttpClient {
    async fn request(
        &self,
        method: HttpMethod,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&serde_json::Value>,
    ) -> anyhow::Result<HttpResponse> {
        let mut builder = match method {
            HttpMethod::Get => self.get(url),
            HttpMethod::Post => self.post(url),
            HttpMethod::Put => self.put(url),
            HttpMethod::Patch => self.patch(url),
            HttpMethod::Delete => self.delete(url),
        };
        for &(key, value) in headers {
            builder = builder.header(key, value);
        }
        if let Some(json_body) = body {
            builder = builder.json(json_body);
        }
        let resp = builder.send().await.map_err(anyhow::Error::new)?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string(),
                    value.to_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let text = resp.text().await.map_err(anyhow::Error::new)?;
        Ok(HttpResponse::with_headers(status, text, headers))
    }
}

/// Parse `owner` and `repo` from a GitHub HTTPS URL.
///
/// Accepts URLs like:
/// - `https://github.com/owner/repo.git`
/// - `https://github.com/owner/repo`
/// - `https://github.com/owner/repo/`
/// - `https://x-access-token:TOKEN@github.com/owner/repo.git`
pub fn parse_github_owner_repo(url: &str) -> anyhow::Result<(String, String)> {
    // Strip credentials from URLs like https://x-access-token:TOKEN@github.com/...
    let stripped = url.strip_prefix("https://").and_then(|rest| {
        rest.split_once('@')
            .map(|(_, after)| format!("https://{after}"))
    });
    let url = stripped.as_deref().unwrap_or(url);
    let display_url = redacted_url_for_error(url);
    let path = url
        .strip_prefix("https://github.com/")
        .ok_or_else(|| anyhow!("Not a GitHub HTTPS URL: {display_url}"))?;

    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);

    let mut parts = path.split('/');
    let owner = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Missing owner in GitHub URL: {display_url}"))?;
    let repo = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Missing repo in GitHub URL: {display_url}"))?;
    if parts.next().is_some() {
        bail!("GitHub URL must identify one repository: {display_url}");
    }

    Ok((owner.to_string(), repo.to_string()))
}

fn redacted_url_for_error(url: &str) -> String {
    DisplaySafeUrl::parse(url)
        .map_or_else(|_| "<invalid url>".to_string(), |url| url.redacted_string())
}

/// Create a signed JWT for GitHub App authentication (RS256).
///
/// The JWT is valid for 10 minutes with a 60-second clock skew allowance.
pub fn sign_app_jwt(app_id: &str, private_key_pem: &str) -> anyhow::Result<String> {
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use serde::Serialize;

    #[derive(Serialize)]
    struct Claims {
        iss: String,
        iat: i64,
        exp: i64,
    }

    let now = chrono::Utc::now().timestamp();
    let claims = Claims {
        iss: app_id.to_string(),
        iat: now - 60,
        // GitHub rejects an App JWT whose exp sits more than 10 minutes
        // in the future; a boundary-exact mint (now + 600) left zero
        // drift budget and answered 401 on any host with its clock a
        // few seconds ahead (2026-11-22 local bench). 9 minutes of
        // validity keeps the ceiling reachable with 60s of drift
        // budget.
        exp: now + 540,
    };

    let key =
        EncodingKey::from_rsa_pem(private_key_pem.as_bytes()).context("Invalid RSA private key")?;

    let jwt =
        encode(&Header::new(Algorithm::RS256), &claims, &key).context("Failed to sign JWT")?;
    Ok(jwt)
}

/// Standard GitHub API headers for authenticated requests.
pub(crate) fn github_headers(auth: &str) -> [(&str, &str); 3] {
    [
        ("Authorization", auth),
        ("Accept", "application/vnd.github+json"),
        ("User-Agent", "fabro"),
    ]
}

/// Request a scoped Installation Access Token for a specific repository.
///
/// Uses the App JWT to find the installation for `owner/repo`, then requests
/// a token scoped to the given `permissions` on that single repository.
pub async fn create_installation_access_token_with_permissions(
    client: &impl HttpClient,
    jwt: &str,
    owner: &str,
    repo: &str,
    base_url: &str,
    permissions: serde_json::Value,
) -> anyhow::Result<String> {
    create_installation_access_token_with_permissions_and_install_url(
        client,
        jwt,
        owner,
        repo,
        base_url,
        permissions,
        None,
    )
    .await
}

pub async fn create_installation_access_token_with_permissions_and_install_url(
    client: &impl HttpClient,
    jwt: &str,
    owner: &str,
    repo: &str,
    base_url: &str,
    permissions: serde_json::Value,
    install_url: Option<&str>,
) -> anyhow::Result<String> {
    mint_installation_token_with_jwt(
        client,
        jwt,
        owner,
        &[repo.to_string()],
        base_url,
        permissions,
        install_url,
    )
    .await
    .map(|token| token.token)
}

/// Outcome of one GitHub App installation lookup
/// (`GET /repos/{owner}/{repo}/installation`).
///
/// Status interpretation stays with callers because their user guidance
/// differs: the mint path speaks about the owner's App installation, the
/// multi-repository resolution names the specific repository.
pub(crate) enum InstallationLookup {
    Found(u64),
    /// 404: the App cannot see the repository (or is not installed at all).
    NotFound,
    /// Any other non-200 status, with the endpoint and response body.
    ///
    /// The body distinguishes "bad credentials" from rate-limit or abuse
    /// responses that arrive as 401 with the credentials correct, and the
    /// endpoint names WHICH lookup failed (repos-installation); a bare
    /// status cannot do either (2026-10-27: a secondary-rate-limit 401 was
    /// diagnosed for hours because the error pointed only at app_id/key).
    Failed {
        status:   u16,
        endpoint: String,
        body:     String,
    },
}

impl InstallationLookup {
    /// One-line `{endpoint} answered {status}: {body}` detail for error
    /// messages, so every failure arm carries the response body the way the
    /// mint 422 arm does. An empty body still names the endpoint and status.
    ///
    /// Body carriage is a deliberate #1024 decision (a secondary-rate-limit
    /// 401 was undiagnosable without it) under the stated assumption that
    /// GitHub error bodies are `{message, documentation_url}` JSON with no
    /// credentials; the cap below bounds the failure mode of a non-GitHub
    /// intermediary answering instead (an HTML error page must not flood
    /// logs/journals).
    #[must_use]
    pub(crate) fn failure_detail(endpoint: &str, status: u16, body: &str) -> String {
        const BODY_CAP: usize = 1024;
        let body = body.trim();
        let body = if body.is_empty() {
            "<empty response body>".to_string()
        } else if body.chars().count() > BODY_CAP {
            // char-boundary-safe cut: byte slicing could split a
            // multi-byte character and panic
            let cut = body
                .char_indices()
                .map(|(i, _)| i)
                .nth(BODY_CAP)
                .unwrap_or(body.len());
            let total = body.chars().count();
            format!(
                "{}…[truncated, {} of {} chars]",
                &body[..cut],
                BODY_CAP,
                total
            )
        } else {
            body.to_string()
        };
        format!("{endpoint} answered {status}: {body}")
    }
}

/// Look up the App installation covering `owner/repo` and parse its id.
/// Transport and parse failures carry no caller-specific context; callers
/// attach their own.
pub(crate) async fn lookup_installation(
    client: &impl HttpClient,
    jwt: &str,
    base_url: &str,
    owner: &str,
    repo: &str,
) -> anyhow::Result<InstallationLookup> {
    #[derive(Deserialize)]
    struct Installation {
        id: u64,
    }

    let endpoint = format!("{base_url}/repos/{owner}/{repo}/installation");
    let auth = format!("Bearer {jwt}");
    let resp = client
        .request(HttpMethod::Get, &endpoint, &github_headers(&auth), None)
        .await?;
    match resp.status {
        200 => {
            let installation: Installation = resp
                .json()
                .context("Failed to parse installation response")?;
            Ok(InstallationLookup::Found(installation.id))
        }
        404 => Ok(InstallationLookup::NotFound),
        status => Ok(InstallationLookup::Failed {
            status,
            endpoint,
            body: resp.text().to_string(),
        }),
    }
}

async fn mint_installation_token_with_jwt(
    client: &impl HttpClient,
    jwt: &str,
    owner: &str,
    repos: &[String],
    base_url: &str,
    permissions: serde_json::Value,
    install_url: Option<&str>,
) -> anyhow::Result<InstallationToken> {
    let Some(primary_repo) = repos.first() else {
        bail!("installation token mint requires at least one repository");
    };

    // Step 1: Find the installation via the primary repository. Multi-
    // repository callers resolve every repository's installation up front
    // (`GitHubRepositoryAccess::resolve_shared_installation`), so the
    // primary stands for the whole set here.
    let installation_id = match lookup_installation(client, jwt, base_url, owner, primary_repo)
        .await
        .context("Failed to look up GitHub App installation")?
    {
        InstallationLookup::Found(id) => id,
        InstallationLookup::NotFound => {
            let install_url = install_url.map_or_else(
                || format!("https://github.com/organizations/{owner}/settings/installations"),
                str::to_string,
            );
            bail!(
                "GitHub App is not installed for {owner}, or its installation does not \
                 include {owner}/{primary_repo}. Check repository access at {install_url}"
            );
        }
        InstallationLookup::Failed {
            status: 403,
            endpoint,
            body,
        } => {
            bail!(
                "GitHub App installation lookup refused ({}). A suspended \
                 installation is one cause; a rate-limit or abuse response in the \
                 body is another — check the body before re-enabling anything.",
                InstallationLookup::failure_detail(&endpoint, 403, &body)
            );
        }
        InstallationLookup::Failed {
            status: 401,
            endpoint,
            body,
        } => {
            bail!(
                "GitHub App authentication failed ({}). Check that app_id and \
                 GITHUB_APP_PRIVATE_KEY are correct — but if the body above names a \
                 rate limit or abuse detection, the credentials are NOT the cause.",
                InstallationLookup::failure_detail(&endpoint, 401, &body)
            );
        }
        InstallationLookup::Failed {
            status,
            endpoint,
            body,
        } => {
            bail!(
                "Unexpected status looking up GitHub App installation ({})",
                InstallationLookup::failure_detail(&endpoint, status, &body)
            );
        }
    };

    mint_installation_token_for_id_with_jwt(
        client,
        jwt,
        installation_id,
        repos,
        base_url,
        permissions,
    )
    .await
}

/// Create a repository-scoped token for an installation already resolved by
/// the caller.
pub(crate) async fn mint_installation_token_for_id_with_jwt(
    client: &impl HttpClient,
    jwt: &str,
    installation_id: u64,
    repos: &[String],
    base_url: &str,
    permissions: serde_json::Value,
) -> anyhow::Result<InstallationToken> {
    #[derive(Deserialize)]
    struct AccessToken {
        token:      String,
        expires_at: DateTime<Utc>,
    }

    let auth = format!("Bearer {jwt}");
    let token_url = format!("{base_url}/app/installations/{installation_id}/access_tokens");
    let body = serde_json::json!({
        "repositories": repos,
        "permissions": permissions,
    });

    let token_resp = client
        .request(
            HttpMethod::Post,
            &token_url,
            &github_headers(&auth),
            Some(&body),
        )
        .await
        .context("Failed to create installation access token")?;

    match token_resp.status {
        201 => {}
        422 => {
            // GitHub's 422 names the real cause in its body — repository
            // access OR requested permissions beyond the installation's
            // grant. Both are user-actionable; carry the source detail
            // instead of guessing one of them (2026-10-21: a permissions
            // 422 masked as a repository-access error sent the install
            // diagnosis down the wrong path).
            bail!(
                "GitHub refused the installation access token ({}): {} — check the \
                 installation's repository selection AND that the app's permissions \
                 cover the requested scopes (issues: write, metadata: read)",
                repos.join(", "),
                token_resp.text().trim(),
            );
        }
        401 => {
            bail!(
                "GitHub App authentication failed ({}). Check that app_id and \
                 GITHUB_APP_PRIVATE_KEY are correct — but if the body above names a \
                 rate limit or abuse detection, the credentials are NOT the cause.",
                InstallationLookup::failure_detail(&token_url, 401, token_resp.text())
            );
        }
        status => {
            bail!(
                "Unexpected status creating installation access token ({})",
                InstallationLookup::failure_detail(&token_url, status, token_resp.text())
            );
        }
    }

    let access_token: AccessToken = token_resp
        .json()
        .context("Failed to parse access token response")?;

    Ok(InstallationToken {
        token:      access_token.token,
        expires_at: access_token.expires_at,
    })
}

/// Request a scoped Installation Access Token with `contents: write`
/// and `workflows: write` (fabro-11d9: without `workflows`, GitHub
/// refuses any push touching `.github/workflows/**` from an App token,
/// regardless of the app's own permission configuration).
pub async fn create_installation_access_token(
    client: &impl HttpClient,
    jwt: &str,
    owner: &str,
    repo: &str,
    base_url: &str,
) -> anyhow::Result<String> {
    create_installation_access_token_with_permissions(
        client,
        jwt,
        owner,
        repo,
        base_url,
        serde_json::json!({ "contents": "write", "workflows": "write" }),
    )
    .await
}

/// Request a scoped Installation Access Token with `contents: write`,
/// `pull_requests: write`, and `workflows: write`. Used for creating
/// pull requests (fabro-11d9: merging PRs that modify workflow files
/// also requires the `workflows` permission).
pub async fn create_installation_access_token_for_pr(
    client: &impl HttpClient,
    jwt: &str,
    owner: &str,
    repo: &str,
    base_url: &str,
) -> anyhow::Result<String> {
    create_installation_access_token_with_permissions(
        client,
        jwt,
        owner,
        repo,
        base_url,
        serde_json::json!({ "contents": "write", "pull_requests": "write", "workflows": "write" }),
    )
    .await
}

/// Pull request created on, or reconciled from, GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedPullRequest {
    pub html_url: String,
    pub number:   u64,
    pub node_id:  String,
    pub title:    String,
}

/// Find an open pull request that already carries the expected head commit.
///
/// This supports recovery when GitHub created a pull request but the caller
/// stopped before it could persist the result locally.
pub async fn find_open_pull_request(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    base: &str,
    head: &str,
    expected_head_sha: &str,
) -> anyhow::Result<Option<CreatedPullRequest>> {
    let client = ctx.http_client()?;
    find_open_pull_request_with_client(&client, ctx, owner, repo, base, head, expected_head_sha)
        .await
}

/// One repository pull request as the label door (ADR-0040) lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ListedPullRequest {
    pub number:      u64,
    pub title:       String,
    pub state:       String,
    pub html_url:    String,
    pub labels:      Vec<String>,
    /// The head branch name. The issues endpoint does not carry it, so
    /// the listing joins the pulls endpoint by number; an entry the
    /// pulls page does not name lists `None` (denkhaus/work#1869: the
    /// merger's conflict packet names the branch the resolve pass
    /// materializes).
    pub head_branch: Option<String>,
    /// The pull request's body as the issues endpoint serves it (null
    /// when the forge carries none — denkhaus/work#1957: the merger's
    /// session arm parses the goal convention from title and body to
    /// close the named work items at the merge).
    pub body:        Option<String>,
}

/// The repo-level listing behind the label door: pull requests by state,
/// optionally narrowed to one label. Labels live on the issues endpoint
/// (the pulls endpoint does not carry them), so a label filter queries
/// issues and keeps the entries that are pull requests. The head branch
/// comes from one pulls-endpoint page joined by number (best effort: a
/// failed pulls read lists the entry without a branch).
pub async fn list_pull_requests(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    state: &str,
    label: Option<&str>,
) -> anyhow::Result<Vec<ListedPullRequest>> {
    let client = ctx.http_client()?;
    list_pull_requests_with_client(&client, ctx, owner, repo, state, label).await
}

pub async fn list_pull_requests_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    state: &str,
    label: Option<&str>,
) -> anyhow::Result<Vec<ListedPullRequest>> {
    #[derive(Deserialize)]
    struct IssueLabel {
        name: String,
    }

    #[derive(Deserialize)]
    struct IssueListItem {
        number:       u64,
        title:        String,
        labels:       Vec<IssueLabel>,
        html_url:     String,
        state:        String,
        body:         Option<String>,
        pull_request: Option<serde_json::Value>,
    }

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "write", "pull_requests": "write" }),
        )
        .await?;
    let mut url = DisplaySafeUrl::parse(&format!("{}/repos/{owner}/{repo}/issues", ctx.base_url))
        .context("Failed to build the label door URL")?;
    url.query_pairs_mut()
        .append_pair("state", state)
        .append_pair("per_page", "100");
    if let Some(label) = label {
        url.query_pairs_mut().append_pair("labels", label);
    }
    let auth = format!("Bearer {token}");
    let resp = client
        .request(
            HttpMethod::Get,
            &url.raw_string(),
            &github_headers(&auth),
            None,
        )
        .await
        .context("The label door request failed")?;
    if resp.status != 200 {
        let text = resp.text();
        anyhow::bail!(
            "The label door listing failed: HTTP {}: {}",
            resp.status,
            &text[..text.len().min(512)]
        );
    }
    let items: Vec<IssueListItem> = resp
        .json()
        .context("Decoding the label door listing failed")?;
    let listed: Vec<ListedPullRequest> = items
        .into_iter()
        .filter_map(|item| {
            // Only entries that are pull requests — plain issues never
            // reach the label door.
            item.pull_request.as_ref()?;
            Some(ListedPullRequest {
                number:      item.number,
                title:       item.title,
                state:       item.state,
                html_url:    item.html_url,
                labels:      item.labels.into_iter().map(|label| label.name).collect(),
                head_branch: None,
                body:        item.body,
            })
        })
        .collect();
    if listed.is_empty() {
        return Ok(listed);
    }
    // The head branch join: one pulls page over the same state. A
    // failed read is not a failed listing — the entries list without
    // their branch, and the merge door's conflict still names the PR.
    let heads = pull_request_head_refs(client, &auth, ctx.base_url, owner, repo, state)
        .await
        .unwrap_or_default();
    Ok(listed
        .into_iter()
        .map(|mut item| {
            item.head_branch = heads.get(&item.number).cloned();
            item
        })
        .collect())
}

/// The head branch of every pull request on the first pulls page of the
/// given state, keyed by number.
async fn pull_request_head_refs(
    client: &impl HttpClient,
    auth: &str,
    base_url: &str,
    owner: &str,
    repo: &str,
    state: &str,
) -> anyhow::Result<std::collections::HashMap<u64, String>> {
    #[derive(Deserialize)]
    struct PullRef {
        r#ref: String,
    }
    #[derive(Deserialize)]
    struct PullListItem {
        number: u64,
        head:   PullRef,
    }
    let mut url = DisplaySafeUrl::parse(&format!("{base_url}/repos/{owner}/{repo}/pulls"))
        .context("Failed to build the pulls listing URL")?;
    url.query_pairs_mut()
        .append_pair("state", state)
        .append_pair("per_page", "100");
    let resp = client
        .request(
            HttpMethod::Get,
            &url.raw_string(),
            &github_headers(auth),
            None,
        )
        .await
        .context("The pulls listing request failed")?;
    if resp.status != 200 {
        let text = resp.text();
        anyhow::bail!(
            "The pulls listing failed: HTTP {}: {}",
            resp.status,
            &text[..text.len().min(512)]
        );
    }
    let items: Vec<PullListItem> = resp.json().context("Decoding the pulls listing failed")?;
    Ok(items
        .into_iter()
        .map(|item| (item.number, item.head.r#ref))
        .collect())
}

#[allow(
    clippy::too_many_arguments,
    reason = "Pull request reconciliation needs explicit repo, branch, and commit coordinates."
)]
pub async fn find_open_pull_request_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    base: &str,
    head: &str,
    expected_head_sha: &str,
) -> anyhow::Result<Option<CreatedPullRequest>> {
    #[derive(Deserialize)]
    struct PullRequestHead {
        sha: String,
    }

    #[derive(Deserialize)]
    struct PullRequestListItem {
        html_url: String,
        number:   u64,
        node_id:  String,
        title:    String,
        head:     PullRequestHead,
    }

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "write", "pull_requests": "write", "workflows": "write" }),
        )
        .await?;
    let mut url = DisplaySafeUrl::parse(&format!("{}/repos/{owner}/{repo}/pulls", ctx.base_url))
        .context("Failed to build pull request reconciliation URL")?;
    url.query_pairs_mut()
        .append_pair("state", "open")
        .append_pair("base", base)
        .append_pair("head", &format!("{owner}:{head}"));
    let auth = format!("Bearer {token}");
    let resp = client
        .request(
            HttpMethod::Get,
            &url.raw_string(),
            &github_headers(&auth),
            None,
        )
        .await
        .context("Failed to find an existing pull request")?;
    if resp.status != 200 {
        bail!(
            "Unexpected status {} finding an existing pull request: {}",
            resp.status,
            resp.text()
        );
    }

    let pull_requests = resp
        .json::<Vec<PullRequestListItem>>()
        .context("Failed to parse existing pull request response")?;
    Ok(pull_requests
        .into_iter()
        .find(|pull_request| pull_request.head.sha == expected_head_sha)
        .map(|pull_request| CreatedPullRequest {
            html_url: pull_request.html_url,
            number:   pull_request.number,
            node_id:  pull_request.node_id,
            title:    pull_request.title,
        }))
}

/// Create a pull request on GitHub.
///
/// Signs a JWT, obtains a PR-scoped installation token, and POSTs to the
/// GitHub pulls API.
#[allow(
    clippy::too_many_arguments,
    reason = "Creating a pull request needs explicit repo, branch, and body fields."
)]
pub async fn create_pull_request(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    base: &str,
    head: &str,
    title: &str,
    body: &str,
    draft: bool,
) -> Result<CreatedPullRequest, CreatePullRequestError> {
    let client = ctx.http_client().map_err(CreatePullRequestError::Client)?;
    create_pull_request_with_client(&client, ctx, owner, repo, base, head, title, body, draft).await
}

#[allow(
    clippy::too_many_arguments,
    reason = "Creating a pull request needs explicit repo, branch, and body fields."
)]
pub async fn create_pull_request_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    base: &str,
    head: &str,
    title: &str,
    body: &str,
    draft: bool,
) -> Result<CreatedPullRequest, CreatePullRequestError> {
    #[derive(Deserialize)]
    struct PullRequestResponse {
        html_url: String,
        number:   u64,
        node_id:  String,
    }

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "write", "pull_requests": "write", "workflows": "write" }),
        )
        .await
        .map_err(CreatePullRequestError::Token)?;

    tracing::info!(title = %title, head = %head, base = %base, draft, "Creating pull request");

    let pr_body = serde_json::json!({
        "title": title,
        "head": head,
        "base": base,
        "body": body,
        "draft": draft,
    });

    let url = format!("{}/repos/{owner}/{repo}/pulls", ctx.base_url);
    let auth = format!("Bearer {token}");
    let resp = HttpClient::request(
        client,
        HttpMethod::Post,
        &url,
        &github_headers(&auth),
        Some(&pr_body),
    )
    .await
    .map_err(CreatePullRequestError::Transport)?;

    // GitHub answers 201 on creation; every other status (including other
    // 2xx) is surfaced verbatim through the structured error so callers can
    // classify retryable rate-limit/5xx answers from deterministic 4xx.
    if resp.status != 201 {
        if let Some(rate) = rate_limited(&resp) {
            return Err(rate);
        }
        return Err(CreatePullRequestError::Status {
            status: resp.status,
            body:   resp.text().to_string(),
        });
    }

    let pr: PullRequestResponse = resp.json().map_err(CreatePullRequestError::Parse)?;

    Ok(CreatedPullRequest {
        html_url: pr.html_url,
        number:   pr.number,
        node_id:  pr.node_id,
        title:    title.to_string(),
    })
}

/// Classify a non-2xx pull-request answer as rate-class when GitHub names
/// an exhausted quota (denkhaus/work#1332): a 429, or a 403 whose body
/// says "rate limit" or whose headers carry a `Retry-After` / an
/// exhausted `x-ratelimit-remaining`. Everything else stays a
/// deterministic `Status` for the scope mapping.
fn rate_limited(resp: &HttpResponse) -> Option<CreatePullRequestError> {
    let retry_after = resp
        .header("retry-after")
        .and_then(|value| value.trim().parse::<u64>().ok());
    let remaining_zero = resp
        .header("x-ratelimit-remaining")
        .is_some_and(|value| value.trim() == "0");
    let body_names_rate_limit = resp.text().to_ascii_lowercase().contains("rate limit");
    let is_rate = resp.status == 429
        || (resp.status == 403
            && (body_names_rate_limit || retry_after.is_some() || remaining_zero));
    if !is_rate {
        return None;
    }
    Some(CreatePullRequestError::RateLimited {
        status:           resp.status,
        body:             resp.text().to_string(),
        retry_after_secs: retry_after,
    })
}

fn merge_method_as_graphql_value(method: MergeStrategy) -> &'static str {
    match method {
        MergeStrategy::Merge => "MERGE",
        MergeStrategy::Squash => "SQUASH",
        MergeStrategy::Rebase => "REBASE",
    }
}

/// Enable auto-merge on a pull request via GitHub's GraphQL API.
///
/// Requires the PR's `node_id` (from the REST API response) and a merge method.
/// The repository must have auto-merge enabled in its settings.
pub async fn enable_auto_merge(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    pr_node_id: &str,
    merge_method: MergeStrategy,
) -> anyhow::Result<()> {
    let client = ctx.http_client()?;
    enable_auto_merge_with_client(&client, ctx, owner, repo, pr_node_id, merge_method).await
}

pub async fn enable_auto_merge_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    pr_node_id: &str,
    merge_method: MergeStrategy,
) -> anyhow::Result<()> {
    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "write", "pull_requests": "write", "workflows": "write" }),
        )
        .await?;

    let graphql_value = merge_method_as_graphql_value(merge_method);
    let query = format!(
        r#"mutation {{
  enablePullRequestAutoMerge(input: {{pullRequestId: "{pr_node_id}", mergeMethod: {graphql_value}}}) {{
    pullRequest {{
      autoMergeRequest {{
        enabledAt
        mergeMethod
      }}
    }}
  }}
}}"#,
    );

    tracing::debug!(
        pr_node_id,
        merge_method = graphql_value,
        "Enabling auto-merge"
    );

    let graphql_url = format!("{}/graphql", ctx.base_url);
    let auth = format!("Bearer {token}");
    let graphql_body = serde_json::json!({ "query": query });
    let resp = HttpClient::request(
        client,
        HttpMethod::Post,
        &graphql_url,
        &[("Authorization", auth.as_str()), ("User-Agent", "fabro")],
        Some(&graphql_body),
    )
    .await
    .context("Failed to enable auto-merge")?;

    let status = resp.status;
    let body: serde_json::Value = resp.json().context("Failed to parse auto-merge response")?;

    if !(200..300).contains(&status) {
        bail!("Auto-merge request failed ({status}): {body}");
    }

    if let Some(errors) = body.get("errors") {
        bail!("Auto-merge GraphQL error: {errors}");
    }

    tracing::info!(pr_node_id, "Auto-merge enabled");
    Ok(())
}

/// Classify an `enablePullRequestAutoMerge` failure message (fabro-b4ed).
///
/// GitHub only accepts the mutation on a protected base branch. On an
/// unprotected base it answers with "Protected branch rules not
/// configured" or "Pull request is in clean status" (the PR is instantly
/// mergeable, so there is nothing for auto-merge to gate on). Both mean
/// the same dead end: no rule will ever merge this pull request
/// automatically. Substring matching is intentional — GitHub surfaces
/// these as GraphQL error strings, not typed error codes.
#[must_use]
pub fn is_unprotected_base_auto_merge_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("protected branch rules not configured")
        || message.contains("pull request is in clean status")
}

/// Convert a Git SSH URL to HTTPS format for token-based authentication.
///
/// SSH URLs like `git@github.com:owner/repo.git` become
/// `https://github.com/owner/repo.git`. URLs that are already HTTPS
/// (or any other non-SSH format) are returned unchanged.
pub fn ssh_url_to_https(url: &str) -> String {
    // Match `git@<host>:<path>` (standard SSH URL format)
    if let Some(rest) = url.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            return format!("https://{host}/{path}");
        }
    }
    // Match `ssh://git@<host>/<path>`
    if let Some(rest) = url.strip_prefix("ssh://git@") {
        return format!("https://{rest}");
    }
    url.to_string()
}

/// Every URL a raw origin can denote under `url.<replacement>.insteadOf`
/// config rewrites: the raw URL itself, git's forward rewrite (matcher prefix
/// replaced by the replacement), and the inverse rewrite that recovers the
/// pre-rewrite form for origins stored in rewritten form.
///
/// Git allows multiple `insteadOf` matchers per replacement key; each pair
/// yields its own candidates. Use with [`normalize_repo_origin_url`] to
/// compare or canonicalize origins across differently-configured hosts.
pub fn rewrite_candidates(raw_origin: &str, rewrites: &[(String, String)]) -> Vec<String> {
    let mut candidates = vec![raw_origin.to_string()];
    for (replacement, matcher) in rewrites {
        if let Some(rest) = raw_origin.strip_prefix(matcher.as_str()) {
            candidates.push(format!("{replacement}{rest}"));
        }
        if let Some(rest) = raw_origin.strip_prefix(replacement.as_str()) {
            candidates.push(format!("{matcher}{rest}"));
        }
    }
    candidates
}

/// The canonical form of `raw_origin` under `insteadOf` rewrites.
///
/// When the origin is stored in rewritten form (it starts with a replacement
/// prefix, as produced by cloning through an alias), the first
/// inverse-rewritten candidate replaces it: git rewrites at fetch time, so the
/// pre-rewrite form is the URL every other host and service recognizes. Origins
/// stored in pre-rewrite form are returned unchanged — git already applies the
/// rewrite transparently and the stored form is the canonical one.
#[must_use]
pub fn canonicalize_repo_origin_url(raw_origin: &str, rewrites: &[(String, String)]) -> String {
    for (replacement, matcher) in rewrites {
        if let Some(rest) = raw_origin.strip_prefix(replacement.as_str()) {
            return format!("{matcher}{rest}");
        }
    }
    raw_origin.to_string()
}

pub fn normalize_repo_origin_url(url: &str) -> String {
    let https = ssh_url_to_https(url.trim());
    let without_credentials = strip_https_credentials(&https);
    let normalized = normalize_https_host_path(&without_credentials);
    let normalized = normalized.trim_end_matches('/');
    normalized
        .strip_suffix(".git")
        .unwrap_or(normalized)
        .to_string()
}

fn strip_https_credentials(url: &str) -> String {
    let Some(rest) = url.strip_prefix("https://") else {
        return url.to_string();
    };

    match rest.split_once('@') {
        Some((before, after)) if !before.contains('/') => format!("https://{after}"),
        _ => url.to_string(),
    }
}

fn normalize_https_host_path(url: &str) -> String {
    let Some(rest) = url.strip_prefix("https://") else {
        return url.to_string();
    };

    match rest.split_once(':') {
        Some((host, path)) if !host.contains('/') && !path.starts_with('/') => {
            format!("https://{host}/{path}")
        }
        _ => url.to_string(),
    }
}

/// Return the commit SHA at the head of a GitHub branch.
///
/// Returns `None` when the branch does not exist.
pub async fn branch_head_sha(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    branch: &str,
) -> anyhow::Result<Option<String>> {
    let client = ctx.http_client()?;
    branch_head_sha_with_client(&client, ctx, owner, repo, branch).await
}

async fn branch_head_sha_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    branch: &str,
) -> anyhow::Result<Option<String>> {
    #[derive(Deserialize)]
    struct BranchResponse {
        commit: BranchCommit,
    }

    #[derive(Deserialize)]
    struct BranchCommit {
        sha: String,
    }

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "read" }),
        )
        .await?;

    let url = format!("{}/repos/{owner}/{repo}/branches/{branch}", ctx.base_url);
    let auth = format!("Bearer {token}");
    let resp = client
        .request(HttpMethod::Get, &url, &github_headers(&auth), None)
        .await
        .context("Failed to read remote branch head")?;

    match resp.status {
        200 => {
            let branch: BranchResponse = resp
                .json()
                .context("Failed to parse remote branch response")?;
            Ok(Some(branch.commit.sha))
        }
        404 => Ok(None),
        status => bail!("Unexpected status {status} reading branch '{branch}'"),
    }
}

/// What a ref-deletion call did: the ref existed and is gone, or the
/// forge reports it already absent (the same success the git push's
/// "remote ref does not exist" stderr grants the delete cascade).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteRefOutcome {
    /// The forge deleted the ref (HTTP 204).
    Deleted,
    /// The forge reports the ref already absent: nothing to delete, the
    /// cascade is idempotent under retries and hand-deleted branches.
    AlreadyAbsent,
}

/// Delete `refs/heads/{branch}` on `owner/{repo}` through the forge API
/// (`DELETE /repos/{owner}/{repo}/git/refs/heads/{branch}`) with an
/// already-resolved bearer token — the delete cascade's git-free path
/// (denkhaus/work#2068). The token rides the Authorization header only;
/// it never appears in the URL, the body or a rendered error.
pub async fn delete_ref_with_client(
    client: &impl HttpClient,
    base_url: &str,
    token: &str,
    owner: &str,
    repo: &str,
    branch: &str,
) -> anyhow::Result<DeleteRefOutcome> {
    tracing::debug!(
        owner,
        repo,
        branch,
        "Deleting git ref through the forge API"
    );

    let url = format!("{base_url}/repos/{owner}/{repo}/git/refs/heads/{branch}");
    let auth = format!("Bearer {token}");
    let resp = client
        .request(HttpMethod::Delete, &url, &github_headers(&auth), None)
        .await
        .context("Failed to delete git ref")?;

    match resp.status {
        204 => Ok(DeleteRefOutcome::Deleted),
        // A ref that is already gone answers 422 with the documented
        // "Reference does not exist" message; some proxies answer a bare
        // 404. Both are the same success: the branch is gone.
        422 if ref_does_not_exist(resp.text()) => Ok(DeleteRefOutcome::AlreadyAbsent),
        404 => Ok(DeleteRefOutcome::AlreadyAbsent),
        401 | 403 => Err(anyhow!(
            "Authentication failed deleting git ref ({})",
            resp.status
        )),
        status => Err(anyhow!(
            "Unexpected status {status} deleting git ref: {}",
            resp.text()
        )),
    }
}

/// Whether a 422 body names the missing-ref condition (case-insensitive:
/// the documented message is "Reference does not exist"; the git push's
/// stderr form is "remote ref does not exist").
fn ref_does_not_exist(body: &str) -> bool {
    let body = body.to_lowercase();
    body.contains("reference does not exist") || body.contains("ref does not exist")
}

/// Check whether a GitHub App is installed for a specific repository.
///
/// Uses the App JWT to query `GET /repos/{owner}/{repo}/installation`.
/// Returns `Ok(true)` on 200, `Ok(false)` on 404.
pub async fn check_app_installed(
    client: &impl HttpClient,
    jwt: &str,
    owner: &str,
    repo: &str,
    base_url: &str,
) -> anyhow::Result<bool> {
    let lookup = lookup_installation(client, jwt, base_url, owner, repo)
        .await
        .context("Failed to check GitHub App installation")?;

    match lookup {
        InstallationLookup::Found(_) => Ok(true),
        InstallationLookup::NotFound => Ok(false),
        InstallationLookup::Failed {
            status: 401,
            endpoint,
            body,
        } => bail!(
            "GitHub App authentication failed ({}). Check that app_id and \
             GITHUB_APP_PRIVATE_KEY are correct — but if the body above names a \
             rate limit or abuse detection, the credentials are NOT the cause.",
            InstallationLookup::failure_detail(&endpoint, 401, &body)
        ),
        InstallationLookup::Failed {
            status: 403,
            endpoint,
            body,
        } => bail!(
            "GitHub App installation lookup refused ({}). A suspended \
             installation is one cause; a rate-limit or abuse response in the \
             body is another — check the body before re-enabling anything.",
            InstallationLookup::failure_detail(&endpoint, 403, &body)
        ),
        InstallationLookup::Failed {
            status,
            endpoint,
            body,
        } => {
            bail!(
                "Unexpected status checking GitHub App installation ({})",
                InstallationLookup::failure_detail(&endpoint, status, &body)
            )
        }
    }
}

/// Fetch information about the authenticated GitHub App.
///
/// Uses the App JWT to call `GET /app` and returns the app's slug and owner.
pub async fn get_authenticated_app(
    client: &impl HttpClient,
    jwt: &str,
    base_url: &str,
) -> anyhow::Result<AppInfo> {
    let url = format!("{base_url}/app");
    let auth = format!("Bearer {jwt}");
    let resp = client
        .request(HttpMethod::Get, &url, &github_headers(&auth), None)
        .await
        .context("Failed to fetch GitHub App info")?;

    match resp.status {
        200 => {}
        401 => {
            bail!(
                "GitHub App authentication failed ({}). Check that app_id and \
                 GITHUB_APP_PRIVATE_KEY are correct — but if the body above names a \
                 rate limit or abuse detection, the credentials are NOT the cause.",
                InstallationLookup::failure_detail(&url, 401, resp.text())
            );
        }
        status => {
            bail!(
                "Unexpected status fetching GitHub App info ({})",
                InstallationLookup::failure_detail(&url, status, resp.text())
            );
        }
    }

    resp.json::<AppInfo>()
        .context("Failed to parse GitHub App info")
}

/// Update a GitHub App's webhook URL via `PATCH /app/hook/config`.
///
/// Signs an App JWT and sets the webhook endpoint and content type.
pub async fn update_app_webhook_config(
    app_id: &str,
    private_key_pem: &str,
    webhook_url: &str,
) -> anyhow::Result<()> {
    let jwt = sign_app_jwt(app_id, private_key_pem)?;
    let client = http_client()?;
    let url = format!("{}/app/hook/config", github_api_base_url());
    let auth = format!("Bearer {jwt}");
    let body = serde_json::json!({
        "url": webhook_url,
        "content_type": "json",
    });

    let resp = HttpClient::request(
        &client,
        HttpMethod::Patch,
        &url,
        &github_headers(&auth),
        Some(&body),
    )
    .await
    .context("Failed to update GitHub App webhook")?;

    if !(200..300).contains(&resp.status) {
        bail!("GitHub API returned {}: {}", resp.status, resp.text());
    }

    Ok(())
}

/// Required credentials for an authenticated GitHub HTTPS clone.
///
/// The password is redacted from `Debug` output and should only be exposed at
/// the point where it is passed to Git.
#[derive(Clone, Debug)]
pub struct GitCloneCredentials {
    username: String,
    password: SecretString,
}

impl GitCloneCredentials {
    fn from_token(token: String) -> anyhow::Result<Self> {
        if token.is_empty() {
            bail!("GitHub clone credential token is empty");
        }
        Ok(Self {
            username: "x-access-token".to_string(),
            password: SecretString::new(token),
        })
    }

    /// The username passed to Git's HTTPS basic authentication.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The secret passed to Git's HTTPS basic authentication.
    ///
    /// Callers must not log or persist the returned value.
    #[must_use]
    pub fn password(&self) -> &str {
        self.password.expose()
    }
}

/// Resolve Git clone credentials for a GitHub repository.
///
/// Always generates credentials regardless of repository visibility because
/// the token is needed for pushing from the sandbox.
///
/// # Errors
///
/// Returns an error when an installation token is expired, a GitHub App token
/// cannot be minted, the HTTP client cannot be created, or the resolved token
/// is empty.
pub async fn resolve_clone_credentials(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
) -> anyhow::Result<GitCloneCredentials> {
    let token = match ctx.creds {
        GitHubCredentials::Pat(token) => token.clone(),
        GitHubCredentials::Installation(token) => token.valid_token()?.to_string(),
        GitHubCredentials::App(_) => {
            let client = ctx.http_client()?;
            // fabro-11d9: run pushes may touch `.github/workflows/**`;
            // `contents` alone makes GitHub refuse those pushes from an
            // App token.
            mint_git_token(
                &client,
                ctx,
                owner,
                repo,
                serde_json::json!({ "contents": "write", "workflows": "write" }),
            )
            .await?
        }
    };
    GitCloneCredentials::from_token(token)
}

/// Resolve credentials for fetching repository contents without granting a
/// GitHub App token permission to push.
///
/// Static PATs and pre-minted installation tokens retain their configured
/// permissions. App credentials mint a repository-scoped token with
/// `contents: read`.
///
/// # Errors
///
/// Returns an error when an installation token is expired, a GitHub App token
/// cannot be minted, the HTTP client cannot be created, or the resolved token
/// is empty.
pub async fn resolve_read_only_clone_credentials(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
) -> anyhow::Result<GitCloneCredentials> {
    let token = match ctx.creds {
        GitHubCredentials::Pat(token) => token.clone(),
        GitHubCredentials::Installation(token) => token.valid_token()?.to_string(),
        GitHubCredentials::App(_) => {
            let client = ctx.http_client()?;
            mint_git_token(
                &client,
                ctx,
                owner,
                repo,
                serde_json::json!({ "contents": "read" }),
            )
            .await?
        }
    };
    GitCloneCredentials::from_token(token)
}

async fn mint_git_token(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    permissions: serde_json::Value,
) -> anyhow::Result<String> {
    ctx.creds
        .resolve_bearer_token(client, owner, repo, ctx.base_url, permissions)
        .await
}

/// Embed a token into an HTTPS URL for authenticated git operations.
///
/// Converts `https://github.com/owner/repo` to
/// `https://x-access-token:<token>@github.com/owner/repo`.
pub fn embed_token_in_url(url: &str, token: &str) -> anyhow::Result<DisplaySafeUrl> {
    let mut url = DisplaySafeUrl::parse(url).context("Failed to parse GitHub HTTPS URL")?;
    if url.scheme() != "https" {
        bail!("GitHub clone URL must use HTTPS: {}", url.redacted_string());
    }
    url.set_username("x-access-token")
        .map_err(|()| anyhow!("Failed to set GitHub token username"))?;
    url.set_password(Some(token))
        .map_err(|()| anyhow!("Failed to set GitHub token password"))?;
    Ok(url)
}

/// Resolve an authenticated HTTPS URL for a GitHub repository.
///
/// Parses owner/repo from the URL, obtains a fresh installation access token,
/// and returns the URL with embedded credentials.
pub async fn resolve_authenticated_url(
    ctx: &GitHubContext<'_>,
    url: &str,
) -> anyhow::Result<DisplaySafeUrl> {
    let (owner, repo) = parse_github_owner_repo(url)?;
    let credentials = resolve_clone_credentials(ctx, &owner, &repo).await?;
    embed_token_in_url(url, credentials.password())
}

/// Fetch detailed information about a pull request.
pub async fn get_pull_request(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<PullRequestGithubDetail, PullRequestApiError> {
    let client = ctx.http_client()?;
    get_pull_request_with_client(&client, ctx, owner, repo, number).await
}

pub async fn get_pull_request_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<PullRequestGithubDetail, PullRequestApiError> {
    tracing::debug!(owner, repo, number, "Fetching pull request");

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "write", "pull_requests": "write", "workflows": "write" }),
        )
        .await?;

    let url = format!("{}/repos/{owner}/{repo}/pulls/{number}", ctx.base_url);
    let auth = format!("Bearer {token}");
    let resp = client
        .request(HttpMethod::Get, &url, &github_headers(&auth), None)
        .await
        .context("Failed to fetch pull request")?;

    match resp.status {
        200 => {}
        404 => {
            return Err(PullRequestApiError::NotFound {
                owner: owner.to_string(),
                repo: repo.to_string(),
                number,
            });
        }
        401 | 403 => {
            return Err(anyhow!(
                "Authentication failed fetching pull request ({})",
                resp.status
            )
            .into());
        }
        status => {
            return Err(anyhow!(
                "Unexpected status {status} fetching pull request: {}",
                resp.text()
            )
            .into());
        }
    }

    Ok(resp
        .json::<PullRequestGithubDetail>()
        .context("Failed to parse pull request response")?)
}

/// One file of a pull request's diff: the changed path plus GitHub's change
/// status (`added`, `removed`, `modified`, `renamed`, ...). For renames,
/// `previous_filename` names the path the file was moved away from.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PullRequestFileStatus {
    pub filename:          String,
    pub status:            String,
    pub previous_filename: Option<String>,
}

/// List the pull request's changed files with their change statuses.
///
/// Used by the run-PR merge gate (fabro-4ebd): a run pull request must not
/// delete paths outside the run's own change scope.
pub async fn list_pull_request_file_statuses(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<Vec<PullRequestFileStatus>, PullRequestApiError> {
    let client = ctx.http_client()?;
    list_pull_request_file_statuses_with_client(&client, ctx, owner, repo, number).await
}

pub async fn list_pull_request_file_statuses_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<Vec<PullRequestFileStatus>, PullRequestApiError> {
    tracing::debug!(owner, repo, number, "Listing pull request files");

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "pull_requests": "read" }),
        )
        .await?;

    let url = format!(
        "{}/repos/{owner}/{repo}/pulls/{number}/files?per_page=100",
        ctx.base_url
    );
    let auth = format!("Bearer {token}");
    let resp = client
        .request(HttpMethod::Get, &url, &github_headers(&auth), None)
        .await
        .context("Failed to list pull request files")?;

    match resp.status {
        200 => {}
        404 => {
            return Err(PullRequestApiError::NotFound {
                owner: owner.to_string(),
                repo: repo.to_string(),
                number,
            });
        }
        401 | 403 => {
            return Err(anyhow!(
                "Authentication failed listing pull request files ({})",
                resp.status
            )
            .into());
        }
        status => {
            return Err(anyhow!(
                "Unexpected status {status} listing pull request files: {}",
                resp.text()
            )
            .into());
        }
    }

    Ok(resp
        .json::<Vec<PullRequestFileStatus>>()
        .context("Failed to parse pull request files response")?)
}

/// One check-run observation for a PR head ref (name, status, conclusion).
/// `status` is the run state (`queued`, `in_progress`, `completed`), and
/// `conclusion` is set once the run completes (`success`, `failure`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CheckRunSnapshot {
    pub name:       String,
    pub status:     Option<String>,
    pub conclusion: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CheckRunsResponse {
    #[serde(default)]
    check_runs: Vec<CheckRunSnapshot>,
}

/// List the check runs for a commit reference (SHA, branch name, or tag).
///
/// Used by the merged-wait gate verdict (fabro-ee5d): `mergeable_state`
/// alone cannot distinguish a young gate (required checks still queued or
/// running report `blocked`) from a failing one — the check conclusions are
/// the evidence.
pub async fn list_check_runs_for_ref(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    git_ref: &str,
) -> Result<Vec<CheckRunSnapshot>, PullRequestApiError> {
    let client = ctx.http_client()?;
    list_check_runs_for_ref_with_client(&client, ctx, owner, repo, git_ref).await
}

pub async fn list_check_runs_for_ref_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    git_ref: &str,
) -> Result<Vec<CheckRunSnapshot>, PullRequestApiError> {
    tracing::debug!(owner, repo, git_ref, "Fetching check runs");

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "read", "pull_requests": "read" }),
        )
        .await?;

    let url = format!(
        "{}/repos/{owner}/{repo}/commits/{git_ref}/check-runs",
        ctx.base_url
    );
    let auth = format!("Bearer {token}");
    let resp = client
        .request(HttpMethod::Get, &url, &github_headers(&auth), None)
        .await
        .context("Failed to fetch check runs")?;

    match resp.status {
        200 => {}
        // A ref with no check runs (or a not-yet-created commit ref) is not
        // an error for the gate verdict: it is simply no failure evidence.
        404 => return Ok(Vec::new()),
        401 | 403 => {
            return Err(anyhow!(
                "Authentication failed fetching check runs ({})",
                resp.status
            )
            .into());
        }
        status => {
            return Err(anyhow!(
                "Unexpected status {status} fetching check runs: {}",
                resp.text()
            )
            .into());
        }
    }

    Ok(resp
        .json::<CheckRunsResponse>()
        .context("Failed to parse check runs response")?
        .check_runs)
}

/// Merge a pull request.
/// Merge a pull request, returning the merge commit's SHA when GitHub's
/// response carries it (work#1933: the run-files fallback resolves a
/// deleted branch through the merge commit's second parent). A response
/// body without a parseable `sha` merges all the same and returns `None`
/// — the merged-wait's observation recovers the SHA from the PR detail.
///
/// `commit_message` (denkhaus/work#2157) replaces the squash commit's
/// default body when given — the merge door stamps the claimed work
/// item key there as a durable trailer so key-anchored landedness
/// checks resolve the merge mechanically. `None` keeps GitHub's
/// default body (the commit list for a squash).
pub async fn merge_pull_request(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
    method: MergeStrategy,
    commit_message: Option<&str>,
) -> Result<Option<String>, PullRequestApiError> {
    let client = ctx.http_client()?;
    merge_pull_request_with_client(&client, ctx, owner, repo, number, method, commit_message).await
}

pub async fn merge_pull_request_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
    method: MergeStrategy,
    commit_message: Option<&str>,
) -> Result<Option<String>, PullRequestApiError> {
    tracing::debug!(owner, repo, number, method = %method, "Merging pull request");

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "write", "pull_requests": "write", "workflows": "write" }),
        )
        .await?;

    let url = format!("{}/repos/{owner}/{repo}/pulls/{number}/merge", ctx.base_url);
    let mut body = serde_json::json!({ "merge_method": method });
    if let Some(message) = commit_message {
        body["commit_message"] = serde_json::Value::String(message.to_string());
    }
    let auth = format!("Bearer {token}");

    let resp = client
        .request(HttpMethod::Put, &url, &github_headers(&auth), Some(&body))
        .await
        .context("Failed to merge pull request")?;

    match resp.status {
        200 => {
            let sha = serde_json::from_str::<serde_json::Value>(resp.text())
                .ok()
                .and_then(|merged| merged["sha"].as_str().map(str::to_string));
            Ok(sha)
        }
        // 405 (not mergeable — the method or the PR state refuses) and
        // 409 (a real merge conflict) are the SAME routing signal for
        // the merger: the door answers merge_conflict and the fast path
        // parks the run for the agent pass (fabro #1117 — typed, never
        // prose-matched).
        405 | 409 => Err(PullRequestApiError::Conflict {
            number,
            status: resp.status,
            body: resp.text().to_string(),
        }),
        404 => Err(PullRequestApiError::NotFound {
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        }),
        401 | 403 => Err(anyhow!(
            "Authentication failed merging pull request ({})",
            resp.status
        )
        .into()),
        status => Err(anyhow!(
            "Unexpected status {status} merging pull request: {}",
            resp.text()
        )
        .into()),
    }
}

/// Close a pull request.
pub async fn close_pull_request(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<(), PullRequestApiError> {
    let client = ctx.http_client()?;
    close_pull_request_with_client(&client, ctx, owner, repo, number).await
}

pub async fn close_pull_request_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<(), PullRequestApiError> {
    tracing::debug!(owner, repo, number, "Closing pull request");

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "write", "pull_requests": "write", "workflows": "write" }),
        )
        .await?;

    let url = format!("{}/repos/{owner}/{repo}/pulls/{number}", ctx.base_url);
    let body = serde_json::json!({ "state": "closed" });
    let auth = format!("Bearer {token}");

    let resp = client
        .request(HttpMethod::Patch, &url, &github_headers(&auth), Some(&body))
        .await
        .context("Failed to close pull request")?;

    match resp.status {
        200 => Ok(()),
        404 => Err(PullRequestApiError::NotFound {
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        }),
        401 | 403 => Err(anyhow!(
            "Authentication failed closing pull request ({})",
            resp.status
        )
        .into()),
        status => Err(anyhow!(
            "Unexpected status {status} closing pull request: {}",
            resp.text()
        )
        .into()),
    }
}

/// Ask GitHub to update a pull request's branch with the latest base changes
/// (the update-branch API, fabro-94e8).
///
/// HTTP 422 (and 409) surface as [`PullRequestApiError::Conflict`]: head and
/// base conflict in a way GitHub will not auto-resolve, and callers must not
/// treat that as a generic failure.
pub async fn update_pull_request_branch(
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<(), PullRequestApiError> {
    let client = ctx.http_client()?;
    update_pull_request_branch_with_client(&client, ctx, owner, repo, number).await
}

pub async fn update_pull_request_branch_with_client(
    client: &impl HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<(), PullRequestApiError> {
    tracing::debug!(owner, repo, number, "Updating pull request branch");

    let token = ctx
        .creds
        .resolve_bearer_token(
            client,
            owner,
            repo,
            ctx.base_url,
            serde_json::json!({ "contents": "write", "pull_requests": "write", "workflows": "write" }),
        )
        .await?;

    let url = format!(
        "{}/repos/{owner}/{repo}/pulls/{number}/update-branch",
        ctx.base_url
    );
    let auth = format!("Bearer {token}");

    let resp = client
        .request(HttpMethod::Put, &url, &github_headers(&auth), None)
        .await
        .context("Failed to update pull request branch")?;

    match resp.status {
        // GitHub answers 202 Accepted when the update is queued.
        202 => Ok(()),
        409 | 422 => Err(PullRequestApiError::Conflict {
            number,
            status: resp.status,
            body: resp.text().to_string(),
        }),
        404 => Err(PullRequestApiError::NotFound {
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        }),
        401 | 403 => Err(anyhow!(
            "Authentication failed updating pull request branch ({})",
            resp.status
        )
        .into()),
        status => Err(anyhow!(
            "Unexpected status {status} updating pull request branch: {}",
            resp.text()
        )
        .into()),
    }
}

/// Request a scoped Installation Access Token with `issues: write`
/// and `organization_projects: write`. Used for GitHub Projects V2.
pub async fn create_installation_access_token_for_projects(
    client: &impl HttpClient,
    jwt: &str,
    owner: &str,
    repo: &str,
    base_url: &str,
) -> anyhow::Result<String> {
    create_installation_access_token_with_permissions(
        client,
        jwt,
        owner,
        repo,
        base_url,
        serde_json::json!({ "issues": "write", "organization_projects": "write" }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use tracing::{debug, subscriber};
    use tracing_subscriber::fmt::{self as tracing_fmt, MakeWriter};
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::registry;

    use super::*;

    #[test]
    fn decode_pem_env_accepts_raw_pem() {
        let pem = "-----BEGIN TEST KEY-----\nabc\n-----END TEST KEY-----";
        assert_eq!(decode_pem_env("GITHUB_APP_PRIVATE_KEY", pem).unwrap(), pem);
    }

    /// The hand-written Debug (work#1043 finding 6): the PEM never
    /// renders — a derived Debug would put it one `{:?}` from a log —
    /// while the identifying fields stay visible.
    #[test]
    fn debug_never_renders_the_private_key() {
        let creds = GitHubAppCredentials {
            app_id:          "4217".to_string(),
            private_key_pem:
                "-----BEGIN PRIVATE KEY-----\nsecret-material\n-----END PRIVATE KEY-----"
                    .to_string(),
            slug:            Some("acme".to_string()),
        };
        let rendered = format!("{creds:?}");
        assert!(
            rendered.contains("<redacted>") && rendered.contains("GitHubAppCredentials"),
            "the redaction names what it hides: {rendered}"
        );
        assert!(
            !rendered.contains("secret-material") && !rendered.contains("PRIVATE KEY"),
            "no PEM material in the rendered Debug: {rendered}"
        );
        assert!(
            rendered.contains("4217") && rendered.contains("acme"),
            "the useful fields stay visible: {rendered}"
        );
    }

    #[test]
    fn unprotected_base_auto_merge_errors_are_recognized() {
        // fabro-b4ed: both GraphQL failure strings an unprotected base
        // produces must classify as the auto-merge dead end.
        for message in [
            "Auto-merge GraphQL error: [{\"message\":\"Protected branch rules not configured\"}]",
            "Auto-merge GraphQL error: [{\"message\":\"Pull request is in clean status\"}]",
        ] {
            assert!(is_unprotected_base_auto_merge_error(message), "{message}");
        }
    }

    #[test]
    fn other_auto_merge_errors_are_not_unprotected_base() {
        for message in [
            "Failed to enable auto-merge",
            "Auto-merge request failed (500)",
            "Auto-merge GraphQL error: [{\"message\":\"Bad credentials\"}]",
        ] {
            assert!(!is_unprotected_base_auto_merge_error(message), "{message}");
        }
    }

    #[test]
    fn pull_request_api_error_preserves_other_source_chain() {
        let original = anyhow::Error::new(std::io::Error::other("leaf failure"))
            .context("middle context")
            .context("outer context");
        let original_chain = original
            .chain()
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        let err = PullRequestApiError::from(original);
        let wrapped = anyhow::Error::new(err);
        let wrapped_chain = wrapped.chain().map(ToString::to_string).collect::<Vec<_>>();

        assert_eq!(wrapped_chain.len(), original_chain.len());
        for original_cause in original_chain {
            assert!(
                wrapped_chain.iter().any(|cause| cause == &original_cause),
                "missing original cause {original_cause:?} in {wrapped_chain:#?}"
            );
        }
    }

    #[test]
    fn decode_pem_env_accepts_base64_pem() {
        let pem = "-----BEGIN TEST KEY-----\nabc\n-----END TEST KEY-----";
        let encoded = STANDARD.encode(pem);
        assert_eq!(
            decode_pem_env("GITHUB_APP_PRIVATE_KEY", &encoded).unwrap(),
            pem
        );
    }

    #[test]
    fn decode_pem_env_rejects_invalid_base64() {
        let err = decode_pem_env("GITHUB_APP_PRIVATE_KEY", "%%%not-base64%%%").unwrap_err();
        assert!(err.contains("GITHUB_APP_PRIVATE_KEY is not valid PEM or base64"));
    }

    // -----------------------------------------------------------------------
    // parse_github_owner_repo
    // -----------------------------------------------------------------------

    #[test]
    fn parse_https_with_git_suffix() {
        let (owner, repo) = parse_github_owner_repo("https://github.com/owner/repo.git").unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
    }

    #[test]
    fn parse_https_without_git_suffix() {
        let (owner, repo) = parse_github_owner_repo("https://github.com/owner/repo").unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
    }

    #[test]
    fn parse_https_with_trailing_slash() {
        let (owner, repo) = parse_github_owner_repo("https://github.com/owner/repo/").unwrap();
        assert_eq!(owner, "owner");
        assert_eq!(repo, "repo");
    }

    #[test]
    fn parse_rejects_extra_path_components() {
        let error = parse_github_owner_repo("https://github.com/owner/repo/issues").unwrap_err();

        assert!(
            error.to_string().contains("must identify one repository"),
            "got: {error}"
        );
    }

    // -----------------------------------------------------------------------
    // ssh_url_to_https
    // -----------------------------------------------------------------------

    #[test]
    fn ssh_url_to_https_converts_git_at_syntax() {
        assert_eq!(
            ssh_url_to_https("git@github.com:brynary/arc.git"),
            "https://github.com/brynary/arc.git"
        );
    }

    #[test]
    fn ssh_url_to_https_converts_ssh_protocol() {
        assert_eq!(
            ssh_url_to_https("ssh://git@github.com/brynary/arc.git"),
            "https://github.com/brynary/arc.git"
        );
    }

    #[test]
    fn ssh_url_to_https_passes_through_https() {
        assert_eq!(
            ssh_url_to_https("https://github.com/brynary/arc.git"),
            "https://github.com/brynary/arc.git"
        );
    }

    #[test]
    fn rewrite_candidates_keep_the_raw_url() {
        let candidates = rewrite_candidates("https://example.com/owner/repo.git", &[]);
        assert_eq!(candidates, vec!["https://example.com/owner/repo.git"]);
    }

    #[test]
    fn rewrite_candidates_recover_canonical_form_from_alias_origin() {
        // Origin stored in rewritten form: the inverse rewrite recovers the
        // canonical URL the run spec stores.
        let rewrites = vec![(
            "git@denkhaus.github.com:denkhaus/".to_string(),
            "https://github.com/denkhaus/".to_string(),
        )];
        let candidates =
            rewrite_candidates("git@denkhaus.github.com:denkhaus/fabro.git", &rewrites);
        assert!(candidates.contains(&"https://github.com/denkhaus/fabro.git".to_string()));
    }

    #[test]
    fn rewrite_candidates_apply_forward_rewrite_to_canonical_origin() {
        // Origin stored canonically: git's forward rewrite yields the alias
        // form actually used for fetches and pushes.
        let rewrites = vec![(
            "git@denkhaus.github.com:denkhaus/".to_string(),
            "git@github.com:denkhaus/".to_string(),
        )];
        let candidates = rewrite_candidates("git@github.com:denkhaus/fabro.git", &rewrites);
        assert!(candidates.contains(&"git@denkhaus.github.com:denkhaus/fabro.git".to_string()));
    }

    #[test]
    fn canonicalize_recovers_pre_rewrite_form_for_alias_origins() {
        let rewrites = vec![(
            "git@denkhaus.github.com:denkhaus/".to_string(),
            "https://github.com/denkhaus/".to_string(),
        )];
        assert_eq!(
            canonicalize_repo_origin_url("git@denkhaus.github.com:denkhaus/fabro.git", &rewrites),
            "https://github.com/denkhaus/fabro.git"
        );
    }

    #[test]
    fn canonicalize_keeps_canonically_stored_origins_unchanged() {
        // Git applies the rewrite at fetch time; the stored pre-rewrite form
        // is already the canonical URL and must not be transformed.
        let rewrites = vec![(
            "git@denkhaus.github.com:denkhaus/".to_string(),
            "https://github.com/denkhaus/".to_string(),
        )];
        assert_eq!(
            canonicalize_repo_origin_url("https://github.com/denkhaus/fabro.git", &rewrites),
            "https://github.com/denkhaus/fabro.git"
        );
    }

    #[test]
    fn normalize_repo_origin_url_converts_ssh_and_trims_git_suffix() {
        assert_eq!(
            normalize_repo_origin_url("git@github.com:brynary/arc.git"),
            "https://github.com/brynary/arc"
        );
    }

    #[test]
    fn normalize_repo_origin_url_strips_credentials_and_trailing_slash() {
        assert_eq!(
            normalize_repo_origin_url("https://token@github.com/acme/widgets.git/"),
            "https://github.com/acme/widgets"
        );
    }

    #[test]
    fn normalize_repo_origin_url_handles_sanitized_git_at_shape() {
        assert_eq!(
            normalize_repo_origin_url("https://***@github.com:acme/widgets.git"),
            "https://github.com/acme/widgets"
        );
    }

    #[test]
    fn parse_github_url_with_credentials() {
        let (owner, repo) = parse_github_owner_repo(
            "https://x-access-token:ghs_abc123@github.com/acme/widgets.git",
        )
        .unwrap();
        assert_eq!(owner, "acme");
        assert_eq!(repo, "widgets");
    }

    #[test]
    fn parse_github_url_with_credentials_no_password() {
        let (owner, repo) =
            parse_github_owner_repo("https://token@github.com/acme/widgets.git").unwrap();
        assert_eq!(owner, "acme");
        assert_eq!(repo, "widgets");
    }

    #[test]
    fn parse_credentials_non_github_still_errors() {
        let result = parse_github_owner_repo("https://user:pass@gitlab.com/owner/repo");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Not a GitHub HTTPS URL")
        );
    }

    #[test]
    fn embed_token_in_url_redacts_display_and_keeps_raw_access() {
        let url = embed_token_in_url("https://github.com/acme/widgets.git", "ghs_abc123").unwrap();

        assert_eq!(
            url.redacted_string(),
            "https://x-access-token:****@github.com/acme/widgets.git"
        );
        assert_eq!(
            url.raw_string(),
            "https://x-access-token:ghs_abc123@github.com/acme/widgets.git"
        );
    }

    #[test]
    fn logging_embedded_token_url_does_not_emit_token() {
        let output = CapturedTrace::default();
        let subscriber = registry().with(
            tracing_fmt::layer()
                .with_writer(output.clone())
                .without_time()
                .with_target(false),
        );

        subscriber::with_default(subscriber, || {
            let url =
                embed_token_in_url("https://github.com/acme/widgets.git", "ghs_abc123").unwrap();
            debug!(?url, %url, "resolved authenticated GitHub URL");
        });

        let formatted = output.captured_output();
        assert!(formatted.contains("x-access-token:****@"));
        assert!(!formatted.contains("ghs_abc123"));
    }

    #[derive(Clone, Default)]
    struct CapturedTrace {
        buffer: Arc<Mutex<Vec<u8>>>,
    }

    impl CapturedTrace {
        fn captured_output(&self) -> String {
            let buffer = self.buffer.lock().unwrap();
            String::from_utf8(buffer.clone()).unwrap()
        }
    }

    impl<'writer> MakeWriter<'writer> for CapturedTrace {
        type Writer = CapturedTraceWriter;

        fn make_writer(&'writer self) -> Self::Writer {
            CapturedTraceWriter {
                buffer: Arc::clone(&self.buffer),
            }
        }
    }

    struct CapturedTraceWriter {
        buffer: Arc<Mutex<Vec<u8>>>,
    }

    impl io::Write for CapturedTraceWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.buffer.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn parse_non_github_url_errors() {
        let result = parse_github_owner_repo("https://gitlab.com/owner/repo");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Not a GitHub HTTPS URL")
        );
    }

    #[test]
    fn parse_missing_repo_errors() {
        let result = parse_github_owner_repo("https://github.com/owner");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Missing repo"));
    }

    #[test]
    fn parse_empty_string_errors() {
        let result = parse_github_owner_repo("");
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // sign_app_jwt
    // -----------------------------------------------------------------------

    fn test_rsa_key() -> &'static str {
        tests_mock::test_rsa_key()
    }

    #[test]
    fn jwt_is_three_part_string() {
        let pem = test_rsa_key();
        let jwt = sign_app_jwt("12345", pem).unwrap();
        assert_eq!(jwt.split('.').count(), 3);
    }

    #[test]
    fn jwt_has_rs256_header() {
        let pem = test_rsa_key();
        let jwt = sign_app_jwt("12345", pem).unwrap();
        let header_b64 = jwt.split('.').next().unwrap();
        let header_json = URL_SAFE_NO_PAD.decode(header_b64).unwrap();
        let header: serde_json::Value = serde_json::from_slice(&header_json).unwrap();
        assert_eq!(header["alg"], "RS256");
    }

    #[test]
    fn jwt_has_correct_claims() {
        let pem = test_rsa_key();
        let jwt = sign_app_jwt("99999", pem).unwrap();
        let payload_b64 = jwt.split('.').nth(1).unwrap();
        let payload_json = URL_SAFE_NO_PAD.decode(payload_b64).unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&payload_json).unwrap();
        assert_eq!(claims["iss"], "99999");

        let now = chrono::Utc::now().timestamp();
        let iat = claims["iat"].as_i64().unwrap();
        let exp = claims["exp"].as_i64().unwrap();
        // iat should be ~60s before now
        assert!((now - 60 - iat).abs() < 5);
        // exp should be ~9min after now (GitHub rejects exps more than
        // 10min in the future, so the mint carries a 60s drift budget)
        assert!((now + 540 - exp).abs() < 5);
    }

    // GitHub rejects an App JWT whose exp sits more than 10 minutes in
    // the future (2026-11-22 local bench: a +6s clock drift put the
    // boundary-exact mint at 606s and every installation-token mint
    // answered 401 "Expiration time claim ('exp') is too far in the
    // future"). The mint therefore budgets drift: validity from iat
    // stays within the 10-minute ceiling, leaving exp - mint-now at
    // 540s. This pin reads the DRIFT BUDGET off the signed claims so a
    // boundary-exact regression (exp = iat + 660) goes red.
    #[test]
    fn jwt_exp_leaves_future_drift_budget() {
        let pem = test_rsa_key();
        let jwt = sign_app_jwt("12345", pem).unwrap();
        let payload_b64 = jwt.split('.').nth(1).unwrap();
        let payload_json = URL_SAFE_NO_PAD.decode(payload_b64).unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&payload_json).unwrap();

        let iat = claims["iat"].as_i64().expect("iat claim");
        let exp = claims["exp"].as_i64().expect("exp claim");
        let validity_seconds = exp - iat;
        assert!(
            validity_seconds <= 600,
            "GitHub rejects exps more than 10min ahead: the mint spent \
             {validity_seconds}s of validity from iat, leaving no clock-\
             drift budget before GitHub's ceiling"
        );
    }

    #[test]
    fn jwt_invalid_pem_errors() {
        let result = sign_app_jwt("12345", "not-a-pem");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid RSA private key")
        );
    }

    // -----------------------------------------------------------------------
    // MockHttpClient
    // -----------------------------------------------------------------------

    use crate::tests_mock::{self, MockHttpClient};

    // -----------------------------------------------------------------------
    // CreatePullRequestError classification (fabro-67e5)
    // -----------------------------------------------------------------------

    #[test]
    fn create_pull_request_error_retryability_mirrors_preflight_probe() {
        assert!(
            CreatePullRequestError::Status {
                status: 500,
                body:   String::new(),
            }
            .is_retryable()
        );
        assert!(
            CreatePullRequestError::Status {
                status: 503,
                body:   String::new(),
            }
            .is_retryable()
        );
        assert!(CreatePullRequestError::Transport(anyhow::anyhow!("timed out")).is_retryable());
        for status in [401u16, 403, 404, 422] {
            assert!(
                !CreatePullRequestError::Status {
                    status,
                    body: String::new(),
                }
                .is_retryable(),
                "{status} must be deterministic"
            );
        }
        assert!(!CreatePullRequestError::Token(anyhow::anyhow!("mint failed")).is_retryable());
    }

    #[test]
    fn create_pull_request_error_scope_hints_match_preflight_wording() {
        let hint = |status: u16| {
            CreatePullRequestError::Status {
                status,
                body: String::new(),
            }
            .scope_hint()
        };
        assert!(hint(401).is_some_and(|h| h.contains("401 Unauthorized")));
        assert!(
            hint(403).is_some_and(|h| h.contains("pull-requests permission")),
            "403 must name the pull-requests scope"
        );
        assert!(hint(404).is_some_and(|h| h.contains("404 Not Found")));
        assert!(hint(422).is_none());
        assert!(hint(502).is_none());
    }

    #[tokio::test]
    async fn create_pull_request_maps_403_to_status_error() {
        let mock = MockHttpClient::new().on(
            HttpMethod::Post,
            "/repos/owner/repo/pulls",
            403,
            "Resource not accessible by integration",
        );
        let creds = GitHubCredentials::Pat("pat-token".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.example.test");

        let error = create_pull_request_with_client(
            &mock, &ctx, "owner", "repo", "main", "feature", "Title", "Body", false,
        )
        .await
        .expect_err("403 must surface as a Status error");

        let hint = error.scope_hint().expect("403 carries a scope hint");
        assert!(hint.starts_with("403 Forbidden — token lacks the scope"));
        assert!(hint.contains("pull-requests permission"), "{hint}");
        assert!(!error.is_retryable());
    }

    // -----------------------------------------------------------------------
    // Rate-limit classification (denkhaus/work#1332)
    // -----------------------------------------------------------------------

    fn rate_limited_error(
        status: u16,
        body: &str,
        retry_after_secs: Option<u64>,
    ) -> CreatePullRequestError {
        CreatePullRequestError::RateLimited {
            status,
            body: body.to_string(),
            retry_after_secs,
        }
    }

    #[test]
    fn rate_limited_errors_retry_and_carry_no_scope_hint() {
        let error = rate_limited_error(403, "API rate limit exceeded", Some(30));
        assert!(error.is_retryable());
        assert_eq!(error.retry_after(), Some(30));
        assert!(error.scope_hint().is_none());
        assert_eq!(error.failure_class(), "rate");
    }

    #[test]
    fn failure_class_names_scope_and_other_answers() {
        assert_eq!(
            CreatePullRequestError::Status {
                status: 403,
                body:   String::new(),
            }
            .failure_class(),
            "scope"
        );
        assert_eq!(
            CreatePullRequestError::Transport(anyhow::anyhow!("timed out")).failure_class(),
            "other"
        );
    }

    #[tokio::test]
    async fn create_pull_request_classifies_rate_limit_403_with_retry_after() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Post,
                "/repos/owner/repo/pulls",
                403,
                "API rate limit exceeded for installation ID 161242007",
            )
            .with_res_header("Retry-After", "30");
        let creds = GitHubCredentials::Pat("pat-token".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.example.test");

        let error = create_pull_request_with_client(
            &mock, &ctx, "owner", "repo", "main", "feature", "Title", "Body", false,
        )
        .await
        .expect_err("rate-limit 403 must surface as RateLimited");

        assert!(matches!(error, CreatePullRequestError::RateLimited {
            retry_after_secs: Some(30),
            ..
        }));
        assert!(error.is_retryable());
        assert_eq!(error.failure_class(), "rate");
    }

    #[tokio::test]
    async fn create_pull_request_classifies_429_as_rate_limited() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Post,
                "/repos/owner/repo/pulls",
                429,
                "Too many requests",
            )
            .with_res_header("Retry-After", "7");
        let creds = GitHubCredentials::Pat("pat-token".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.example.test");

        let error = create_pull_request_with_client(
            &mock, &ctx, "owner", "repo", "main", "feature", "Title", "Body", false,
        )
        .await
        .expect_err("429 must surface as RateLimited");

        assert!(matches!(error, CreatePullRequestError::RateLimited {
            retry_after_secs: Some(7),
            ..
        }));
        assert!(error.scope_hint().is_none());
    }

    #[tokio::test]
    async fn create_pull_request_classifies_403_with_exhausted_quota_header() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Post,
                "/repos/owner/repo/pulls",
                403,
                "Resource not accessible by integration",
            )
            .with_res_header("x-ratelimit-remaining", "0");
        let creds = GitHubCredentials::Pat("pat-token".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.example.test");

        let error = create_pull_request_with_client(
            &mock, &ctx, "owner", "repo", "main", "feature", "Title", "Body", false,
        )
        .await
        .expect_err("403 with an exhausted quota header must surface as RateLimited");

        assert!(matches!(error, CreatePullRequestError::RateLimited {
            retry_after_secs: None,
            ..
        }));
        assert_eq!(error.failure_class(), "rate");
    }

    // -----------------------------------------------------------------------
    // update_pull_request_branch — success, conflict, not found
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn update_pull_request_branch_accepts_202() {
        let mock = MockHttpClient::new().on(
            HttpMethod::Put,
            "/repos/owner/repo/pulls/42/update-branch",
            202,
            r#"{"message":"Updating pull request branch."}"#,
        );
        let creds = GitHubCredentials::Pat("pat-token".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.example.test");

        update_pull_request_branch_with_client(&mock, &ctx, "owner", "repo", 42)
            .await
            .expect("202 must map to Ok");
        assert_eq!(mock.request_count(), 1);
    }

    #[tokio::test]
    async fn update_pull_request_branch_maps_422_to_conflict() {
        let mock = MockHttpClient::new().on(
            HttpMethod::Put,
            "/repos/owner/repo/pulls/42/update-branch",
            422,
            r#"{"message":"merge conflict between head and base"}"#,
        );
        let creds = GitHubCredentials::Pat("pat-token".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.example.test");

        let error = update_pull_request_branch_with_client(&mock, &ctx, "owner", "repo", 42)
            .await
            .expect_err("422 must surface as a Conflict error");

        assert!(
            matches!(error, PullRequestApiError::Conflict {
                number: 42,
                status: 422,
                ..
            }),
            "expected Conflict, got {error:?}"
        );
    }

    #[tokio::test]
    async fn update_pull_request_branch_maps_404_to_not_found() {
        let mock = MockHttpClient::new().on(
            HttpMethod::Put,
            "/repos/owner/repo/pulls/42/update-branch",
            404,
            r#"{"message":"Not Found"}"#,
        );
        let creds = GitHubCredentials::Pat("pat-token".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.example.test");

        let error = update_pull_request_branch_with_client(&mock, &ctx, "owner", "repo", 42)
            .await
            .expect_err("404 must surface as NotFound");

        assert!(matches!(error, PullRequestApiError::NotFound { .. }));
    }

    // -----------------------------------------------------------------------
    // create_installation_access_token — success
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn app_credentials_mint_installation_token_preserves_expiry() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 123}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/123/access_tokens",
                201,
                r#"{"token": "ghs_xxx", "expires_at": "2026-01-01T12:00:00Z"}"#,
            )
            .with_req_body(r#"{"permissions":{"contents":"write"},"repositories":["repo"]}"#);

        let creds = GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: test_rsa_key().to_string(),
            slug:            None,
        };

        let token = creds
            .mint_installation_token(
                &mock,
                "owner",
                "repo",
                "",
                serde_json::json!({ "contents": "write" }),
                None,
            )
            .await
            .unwrap();

        assert_eq!(token.token, "ghs_xxx");
        assert_eq!(
            token.expires_at,
            "2026-01-01T12:00:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
    }

    /// The multi-repository mint sends one request listing every projected
    /// repository name exactly once, primary first, with the shared
    /// permissions; the installation lookup uses the primary repository.
    #[tokio::test]
    async fn multi_repository_mint_lists_every_repository_name_once() {
        let access = GitHubRepositoryAccess::new(
            Some("git@github.com:owner/repo.git"),
            &[
                "owner/keystone".parse().unwrap(),
                "owner/arc".parse().unwrap(),
            ]
            .into_iter()
            .collect(),
            std::collections::HashMap::from([("contents".to_string(), "read".to_string())]),
        )
        .unwrap()
        .expect("origin should produce an access value");

        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 123}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/123/access_tokens",
                201,
                r#"{"token": "ghs_multi", "expires_at": "2026-01-01T12:00:00Z"}"#,
            )
            .with_req_body(
                r#"{"permissions":{"contents":"read"},"repositories":["repo","arc","keystone"]}"#,
            );

        let creds = GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: test_rsa_key().to_string(),
            slug:            None,
        };

        let token = creds
            .mint_installation_token_for_repositories(
                &mock,
                access.owner(),
                &access.repository_names(),
                "",
                access.permissions_json().unwrap(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(token.token, "ghs_multi");
    }

    #[tokio::test]
    async fn create_iat_requests_contents_and_workflows_write() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 123}"#,
            )
            .with_req_header("Authorization", "Bearer test-jwt")
            .on(
                HttpMethod::Post,
                "/app/installations/123/access_tokens",
                201,
                r#"{"token": "ghs_xxx", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .with_req_header("Authorization", "Bearer test-jwt")
            .with_req_body(
                r#"{"permissions":{"contents":"write","workflows":"write"},"repositories":["repo"]}"#,
            );

        let token = create_installation_access_token(&mock, "test-jwt", "owner", "repo", "")
            .await
            .unwrap();
        assert_eq!(token, "ghs_xxx");
    }

    // -----------------------------------------------------------------------
    // create_installation_access_token — failure modes
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn create_iat_not_installed() {
        let mock =
            MockHttpClient::new().on(HttpMethod::Get, "/repos/owner/repo/installation", 404, "");

        let err = create_installation_access_token(&mock, "jwt", "owner", "repo", "")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not installed"), "got: {err}");
        assert!(err.contains("owner"), "got: {err}");
    }

    #[tokio::test]
    async fn create_iat_not_installed_uses_app_specific_install_url() {
        let mock =
            MockHttpClient::new().on(HttpMethod::Get, "/repos/owner/repo/installation", 404, "");
        let install_url =
            "https://github.com/organizations/owner/settings/apps/fabro-test/installations";

        let err = create_installation_access_token_with_permissions_and_install_url(
            &mock,
            "jwt",
            "owner",
            "repo",
            "",
            serde_json::json!({ "contents": "write" }),
            Some(install_url),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err.contains("not installed"), "got: {err}");
        assert!(err.contains(install_url), "got: {err}");
        assert!(
            !err.contains("https://github.com/organizations/owner/settings/installations"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn create_iat_suspended() {
        let mock =
            MockHttpClient::new().on(HttpMethod::Get, "/repos/owner/repo/installation", 403, "");

        let err = create_installation_access_token(&mock, "jwt", "owner", "repo", "")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("suspended"), "got: {err}");
    }

    #[tokio::test]
    async fn create_iat_no_repo_access() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 123}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/123/access_tokens",
                422,
                "",
            );

        let err = create_installation_access_token(&mock, "jwt", "owner", "repo", "")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("refused the installation access token"),
            "got: {err}"
        );
        assert!(err.contains("repo"), "got: {err}");
    }

    #[tokio::test]
    async fn find_open_pull_request_matches_the_expected_head_commit() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/pulls?state=open&base=main&head=owner%3Afabro%2Frun%2F1",
                200,
                r#"[
                    {
                        "html_url": "https://github.com/owner/repo/pull/40",
                        "number": 40,
                        "node_id": "PR_wrong",
                        "title": "Old head",
                        "head": {"sha": "old-sha"}
                    },
                    {
                        "html_url": "https://github.com/owner/repo/pull/42",
                        "number": 42,
                        "node_id": "PR_expected",
                        "title": "Expected head",
                        "head": {"sha": "final-sha"}
                    }
                ]"#,
            )
            .with_req_header("Authorization", "Bearer ghu_test");
        let creds = GitHubCredentials::Pat("ghu_test".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.test");

        let found = find_open_pull_request_with_client(
            &mock,
            &ctx,
            "owner",
            "repo",
            "main",
            "fabro/run/1",
            "final-sha",
        )
        .await
        .unwrap()
        .expect("matching pull request should be found");

        assert_eq!(found.number, 42);
        assert_eq!(found.node_id, "PR_expected");
        assert_eq!(found.title, "Expected head");
    }

    #[tokio::test]
    async fn create_iat_auth_failed() {
        // A 401 from secondary rate limiting has correct credentials; the
        // error must carry the endpoint and GitHub's body so the diagnosis
        // does not point only at app_id/private key (work#1024).
        let mock = MockHttpClient::new().on(
            HttpMethod::Get,
            "/repos/owner/repo/installation",
            401,
            r#"{"message":"You have exceeded a secondary rate limit"}"#,
        );

        let err = create_installation_access_token(&mock, "jwt", "owner", "repo", "")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("authentication failed"), "got: {err}");
        assert!(
            err.contains("/repos/owner/repo/installation"),
            "endpoint missing: {err}"
        );
        assert!(
            err.contains("secondary rate limit"),
            "response body missing: {err}"
        );
        assert!(
            err.contains("GITHUB_APP_PRIVATE_KEY"),
            "credentials hint missing: {err}"
        );
    }

    #[tokio::test]
    async fn create_iat_mint_auth_failed_carries_body() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                401,
                r#"{"message":"Bad credentials"}"#,
            );

        let err = create_installation_access_token(&mock, "jwt", "owner", "repo", "")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("authentication failed"), "got: {err}");
        assert!(
            err.contains("/app/installations/1/access_tokens"),
            "token-mint endpoint missing: {err}"
        );
        assert!(err.contains("Bad credentials"), "body missing: {err}");
    }

    // -----------------------------------------------------------------------
    // create_installation_access_token_for_pr
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn create_iat_for_pr_requests_pr_permissions() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 456}"#,
            )
            .with_req_header("Authorization", "Bearer test-jwt")
            .on(
                HttpMethod::Post,
                "/app/installations/456/access_tokens",
                201,
                r#"{"token": "ghs_pr_token", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .with_req_header("Authorization", "Bearer test-jwt")
            .with_req_body(
                r#"{"permissions":{"contents":"write","pull_requests":"write","workflows":"write"},"repositories":["repo"]}"#,
            );

        let token = create_installation_access_token_for_pr(&mock, "test-jwt", "owner", "repo", "")
            .await
            .unwrap();
        assert_eq!(token, "ghs_pr_token");
    }

    // -----------------------------------------------------------------------
    // branch_head_sha
    // -----------------------------------------------------------------------

    fn app_creds() -> GitHubCredentials {
        GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: test_rsa_key().to_string(),
            slug:            None,
        })
    }

    /// Mock the installation-token exchange every App-credentialed call makes
    /// before it reaches the endpoint under test.
    fn mock_with_installation_token() -> MockHttpClient {
        MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
    }

    #[tokio::test]
    async fn branch_head_sha_returns_commit_on_200() {
        let mock = mock_with_installation_token().on(
            HttpMethod::Get,
            "/repos/owner/repo/branches/my-branch",
            200,
            r#"{"name": "my-branch", "commit": {"sha": "abc123"}}"#,
        );

        let creds = app_creds();
        let result = branch_head_sha_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            "my-branch",
        )
        .await;

        assert_eq!(result.unwrap(), Some("abc123".to_string()));
    }

    #[tokio::test]
    async fn branch_head_sha_returns_none_on_404() {
        let mock = mock_with_installation_token().on(
            HttpMethod::Get,
            "/repos/owner/repo/branches/no-such-branch",
            404,
            "",
        );

        let creds = app_creds();
        let result = branch_head_sha_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            "no-such-branch",
        )
        .await;

        assert_eq!(result.unwrap(), None);
    }

    #[tokio::test]
    async fn branch_head_sha_returns_error_on_500() {
        let mock = mock_with_installation_token().on(
            HttpMethod::Get,
            "/repos/owner/repo/branches/broken",
            500,
            "",
        );

        let creds = app_creds();
        let result = branch_head_sha_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            "broken",
        )
        .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn branch_head_sha_with_token_uses_direct_bearer_token() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/branches/my-branch",
                200,
                r#"{"name": "my-branch", "commit": {"sha": "abc123"}}"#,
            )
            .with_req_header("Authorization", "Bearer ghu_test");

        let creds = GitHubCredentials::Pat("ghu_test".to_string());
        let result = branch_head_sha_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            "my-branch",
        )
        .await;

        assert_eq!(result.unwrap(), Some("abc123".to_string()));
    }

    // -----------------------------------------------------------------------
    // check_app_installed
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn check_app_installed_returns_true_on_200() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .with_req_header("Authorization", "Bearer test-jwt");

        let result = check_app_installed(&mock, "test-jwt", "owner", "repo", "").await;
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn check_app_installed_returns_false_on_404() {
        let mock =
            MockHttpClient::new().on(HttpMethod::Get, "/repos/owner/repo/installation", 404, "");

        let result = check_app_installed(&mock, "test-jwt", "owner", "repo", "").await;
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn check_app_installed_returns_error_on_401() {
        let mock = MockHttpClient::new().on(
            HttpMethod::Get,
            "/repos/owner/repo/installation",
            401,
            r#"{"message":"You have exceeded a secondary rate limit"}"#,
        );

        let result = check_app_installed(&mock, "test-jwt", "owner", "repo", "").await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("authentication failed"), "expected auth error");
        assert!(
            err.contains("/repos/owner/repo/installation"),
            "endpoint missing: {err}"
        );
        assert!(
            err.contains("secondary rate limit"),
            "response body missing: {err}"
        );
    }

    // -----------------------------------------------------------------------
    // get_authenticated_app
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn get_authenticated_app_success() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/app",
                200,
                r#"{"slug": "my-fabro-app", "owner": {"login": "my-org"}}"#,
            )
            .with_req_header("Authorization", "Bearer test-jwt");

        let info = get_authenticated_app(&mock, "test-jwt", "").await.unwrap();
        assert_eq!(info.slug, "my-fabro-app");
        assert_eq!(info.owner.login, "my-org");
    }

    #[tokio::test]
    async fn get_authenticated_app_auth_failure() {
        let mock = MockHttpClient::new().on(
            HttpMethod::Get,
            "/app",
            401,
            r#"{"message":"Bad credentials"}"#,
        );

        let result = get_authenticated_app(&mock, "bad-jwt", "").await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("authentication failed"), "expected auth error");
        assert!(err.contains("/app"), "endpoint missing: {err}");
        assert!(err.contains("Bad credentials"), "body missing: {err}");
    }

    // -----------------------------------------------------------------------
    // get_pull_request
    // -----------------------------------------------------------------------

    fn mock_pr_json() -> &'static str {
        r#"{
            "number": 42,
            "title": "Fix the bug",
            "body": "Detailed description",
            "state": "open",
            "draft": false,
            "merged": false,
            "merged_at": null,
            "mergeable": true,
            "additions": 10,
            "deletions": 3,
            "changed_files": 2,
            "html_url": "https://github.com/owner/repo/pull/42",
            "user": {"login": "testuser"},
            "head": {"ref": "feature-branch"},
            "base": {"ref": "main"},
            "created_at": "2026-01-01T12:00:00Z",
            "updated_at": "2026-01-02T12:00:00Z"
        }"#
    }

    #[tokio::test]
    async fn get_pr_success() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/pulls/42",
                200,
                mock_pr_json(),
            );

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        let detail = get_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            42,
        )
        .await
        .unwrap();

        assert_eq!(detail.number, 42);
        assert_eq!(detail.title, "Fix the bug");
        assert_eq!(detail.state, "open");
        assert!(!detail.merged);
        assert_eq!(detail.merged_at, None);
        assert_eq!(detail.additions, 10);
        assert_eq!(detail.deletions, 3);
        assert_eq!(detail.changed_files, 2);
        assert_eq!(detail.user.login, "testuser");
        assert_eq!(detail.head.ref_name, "feature-branch");
        assert_eq!(detail.base.ref_name, "main");
    }

    #[tokio::test]
    async fn get_pr_not_found() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(HttpMethod::Get, "/repos/owner/repo/pulls/999", 404, "");

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        let err = get_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            999,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                PullRequestApiError::NotFound {
                    number: 999,
                    ref owner,
                    ref repo,
                } if owner == "owner" && repo == "repo"
            ),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn get_pr_with_token_uses_direct_bearer_token() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/pulls/42",
                200,
                mock_pr_json(),
            )
            .with_req_header("Authorization", "Bearer ghu_test");

        let creds = GitHubCredentials::Pat("ghu_test".to_string());
        let detail = get_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            42,
        )
        .await
        .unwrap();

        assert_eq!(detail.number, 42);
    }

    #[tokio::test]
    async fn resolve_clone_credentials_returns_token_for_token_credentials() {
        let creds = GitHubCredentials::Pat("ghu_test".to_string());

        let credentials =
            resolve_clone_credentials(&GitHubContext::new(&creds, ""), "owner", "repo")
                .await
                .unwrap();

        assert_eq!(credentials.username(), "x-access-token");
        assert_eq!(credentials.password(), "ghu_test");
        assert!(!format!("{credentials:?}").contains("ghu_test"));
    }

    #[tokio::test]
    async fn resolve_read_only_clone_credentials_returns_static_token_unchanged() {
        let creds = GitHubCredentials::Pat("ghu_test".to_string());

        let credentials =
            resolve_read_only_clone_credentials(&GitHubContext::new(&creds, ""), "owner", "repo")
                .await
                .unwrap();

        assert_eq!(credentials.username(), "x-access-token");
        assert_eq!(credentials.password(), "ghu_test");
    }

    #[tokio::test]
    async fn clone_token_requests_only_contents_write() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 123}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/123/access_tokens",
                201,
                r#"{"token": "ghs_xxx", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .with_req_body(r#"{"permissions":{"contents":"write"},"repositories":["repo"]}"#);
        let credentials = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: test_rsa_key().to_string(),
            slug:            None,
        });
        let context = GitHubContext::new(&credentials, "");
        let token = mint_git_token(
            &mock,
            &context,
            "owner",
            "repo",
            serde_json::json!({ "contents": "write" }),
        )
        .await
        .unwrap();

        assert_eq!(token, "ghs_xxx");
    }

    #[tokio::test]
    async fn read_only_clone_token_requests_only_contents_read() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 123}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/123/access_tokens",
                201,
                r#"{"token": "ghs_xxx", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .with_req_body(r#"{"permissions":{"contents":"read"},"repositories":["repo"]}"#);
        let credentials = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: test_rsa_key().to_string(),
            slug:            None,
        });
        let context = GitHubContext::new(&credentials, "");
        let token = mint_git_token(
            &mock,
            &context,
            "owner",
            "repo",
            serde_json::json!({ "contents": "read" }),
        )
        .await
        .unwrap();

        assert_eq!(token, "ghs_xxx");
    }

    #[test]
    fn installation_token_valid_token_rejects_expired_tokens() {
        let expired = InstallationToken {
            token:      "ghs_expired".to_string(),
            expires_at: chrono::Utc::now() - chrono::Duration::seconds(1),
        };
        assert!(expired.valid_token().is_err());

        let fresh = InstallationToken {
            token:      "ghs_fresh".to_string(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(30),
        };
        assert_eq!(fresh.valid_token().unwrap(), "ghs_fresh");
        assert!(!fresh.near_expiry(std::time::Duration::from_mins(15)));
    }

    #[test]
    fn only_app_credentials_mint_installation_tokens() {
        let app = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: test_rsa_key().to_string(),
            slug:            None,
        });
        let pat = GitHubCredentials::Pat("ghp_personal".to_string());
        let installation = GitHubCredentials::Installation(InstallationToken {
            token:      "ghs_installation".to_string(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(30),
        });

        assert!(app.mints_installation_token());
        assert!(!pat.mints_installation_token());
        assert!(!installation.mints_installation_token());
    }

    #[test]
    fn validate_static_github_token_rejects_installation_tokens() {
        validate_static_github_token("ghp_personal").unwrap();
        validate_static_github_token("gho_oauth").unwrap();
        validate_static_github_token("ghu_user").unwrap();

        let err = validate_static_github_token("ghs_installation")
            .unwrap_err()
            .to_string();
        assert!(err.contains("installation access token"), "got: {err}");
    }

    // -----------------------------------------------------------------------
    // merge_pull_request
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn merge_pr_success() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(
                HttpMethod::Put,
                "/repos/owner/repo/pulls/42/merge",
                200,
                r#"{"merged": true}"#,
            );

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        let sha = merge_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            42,
            MergeStrategy::Squash,
            None,
        )
        .await
        .unwrap();
        assert_eq!(sha, None, "a body without a sha merges and yields None");
    }

    #[tokio::test]
    async fn merge_pr_success_returns_the_merge_commit_sha() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(
                HttpMethod::Put,
                "/repos/owner/repo/pulls/42/merge",
                200,
                r#"{"sha": "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b", "merged": true,
                    "message": "Pull Request successfully merged"}"#,
            );

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        let sha = merge_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            42,
            MergeStrategy::Squash,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            sha.as_deref(),
            Some("1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b")
        );
    }

    #[tokio::test]
    async fn merge_pr_not_mergeable() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(HttpMethod::Put, "/repos/owner/repo/pulls/42/merge", 405, "");

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        let err = merge_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            42,
            MergeStrategy::Squash,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PullRequestApiError::Conflict { status: 405, .. }),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn merge_pr_conflict() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(HttpMethod::Put, "/repos/owner/repo/pulls/42/merge", 409, "");

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        let err = merge_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            42,
            MergeStrategy::Squash,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PullRequestApiError::Conflict { status: 409, .. }),
            "got: {err}"
        );
    }

    /// The work-item stamp (denkhaus/work#2157): a `commit_message` lands
    /// in the merge request body verbatim — the merge door's trailer
    /// block is what key-anchored landedness checks grep for. `None`
    /// (pinned by every test above) keeps the default body.
    #[tokio::test]
    async fn merge_pr_sends_the_commit_message() {
        let stamp = "Merged by the fabro merge door.\n\n\
                     Fabro-Run: 01M9KEFYM026ZSM0VBBTJ3G5GK\n\
                     Fabro-Work-Item: denkhaus/work#2157\n";
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(
                HttpMethod::Put,
                "/repos/owner/repo/pulls/42/merge",
                200,
                r#"{"sha": "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b"}"#,
            )
            .with_req_body(&format!(
                r#"{{"merge_method": "squash", "commit_message": {}}}"#,
                serde_json::json!(stamp)
            ));

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        let sha = merge_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            42,
            MergeStrategy::Squash,
            Some(stamp),
        )
        .await
        .unwrap();
        assert_eq!(
            sha.as_deref(),
            Some("1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b"),
            "the stamped merge still returns the merge commit sha"
        );
    }

    // -----------------------------------------------------------------------
    // close_pull_request
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn close_pr_success() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(
                HttpMethod::Patch,
                "/repos/owner/repo/pulls/42",
                200,
                mock_pr_json(),
            );

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        close_pull_request_with_client(&mock, &GitHubContext::new(&creds, ""), "owner", "repo", 42)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn close_pr_not_found() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/repos/owner/repo/installation",
                200,
                r#"{"id": 1}"#,
            )
            .on(
                HttpMethod::Post,
                "/app/installations/1/access_tokens",
                201,
                r#"{"token": "ghs_test", "expires_at": "2099-01-01T00:00:00Z"}"#,
            )
            .on(HttpMethod::Patch, "/repos/owner/repo/pulls/999", 404, "");

        let pem = test_rsa_key();
        let creds = GitHubCredentials::App(GitHubAppCredentials {
            app_id:          "test".to_string(),
            private_key_pem: pem.to_string(),
            slug:            None,
        });
        let err = close_pull_request_with_client(
            &mock,
            &GitHubContext::new(&creds, ""),
            "owner",
            "repo",
            999,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                PullRequestApiError::NotFound {
                    number: 999,
                    ref owner,
                    ref repo,
                } if owner == "owner" && repo == "repo"
            ),
            "got: {err}"
        );
    }

    #[test]
    fn failure_detail_caps_oversized_bodies() {
        // A non-GitHub intermediary (proxy, captive portal) answering with
        // an HTML error page must not flood logs/journals through the
        // #1024 body carriage; the cut must land on a char boundary even
        // for multi-byte text (sprint-60 standards review).
        let oversized = "ü".repeat(3000);
        let detail = InstallationLookup::failure_detail("/x", 401, &oversized);
        assert!(
            detail.contains("[truncated, 1024 of 3000 chars]"),
            "got: {detail}"
        );
        assert!(
            detail.len() < 2200,
            "cap did not bite: {} bytes",
            detail.len()
        );

        let normal = r#"{"message":"secondary rate limit"}"#;
        let detail = InstallationLookup::failure_detail("/x", 401, normal);
        assert_eq!(
            detail,
            "/x answered 401: {\"message\":\"secondary rate limit\"}"
        );

        let detail = InstallationLookup::failure_detail("/x", 401, "  ");
        assert_eq!(detail, "/x answered 401: <empty response body>");
    }

    /// The forge deleted the ref: 204 is the Deleted outcome.
    #[tokio::test]
    async fn delete_ref_maps_204_to_deleted() {
        use crate::tests_mock::MockHttpClient;

        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Delete,
                "/repos/acme/widgets/git/refs/heads/fabro/run/x",
                204,
                "",
            )
            .with_req_header("Authorization", "Bearer test-token");

        let outcome = delete_ref_with_client(
            &mock,
            "https://api.github.com",
            "test-token",
            "acme",
            "widgets",
            "fabro/run/x",
        )
        .await
        .expect("the deletion answers 204");

        assert_eq!(outcome, DeleteRefOutcome::Deleted);
        assert_eq!(mock.request_count(), 1, "exactly one DELETE call");
    }

    /// The documented missing-ref answer: a 422 whose body names
    /// "Reference does not exist" is AlreadyAbsent — the same success
    /// the git push's "remote ref does not exist" stderr grants.
    #[tokio::test]
    async fn delete_ref_maps_the_documented_422_to_already_absent() {
        use crate::tests_mock::MockHttpClient;

        let mock = MockHttpClient::new().on(
            HttpMethod::Delete,
            "/repos/acme/widgets/git/refs/heads/fabro/run/x",
            422,
            r#"{"message":"Reference does not exist","documentation_url":"https://docs.github.com/rest/git/refs#delete-a-reference"}"#,
        );

        let outcome = delete_ref_with_client(
            &mock,
            "https://api.github.com",
            "test-token",
            "acme",
            "widgets",
            "fabro/run/x",
        )
        .await
        .expect("a missing ref is a success for the idempotent cascade");

        assert_eq!(outcome, DeleteRefOutcome::AlreadyAbsent);
    }

    /// Some proxies answer a bare 404 for the same condition.
    #[tokio::test]
    async fn delete_ref_maps_404_to_already_absent() {
        use crate::tests_mock::MockHttpClient;

        let mock = MockHttpClient::new().on(
            HttpMethod::Delete,
            "/repos/acme/widgets/git/refs/heads/fabro/run/x",
            404,
            r#"{"message":"Not Found"}"#,
        );

        let outcome = delete_ref_with_client(
            &mock,
            "https://api.github.com",
            "test-token",
            "acme",
            "widgets",
            "fabro/run/x",
        )
        .await
        .expect("a missing ref is a success for the idempotent cascade");

        assert_eq!(outcome, DeleteRefOutcome::AlreadyAbsent);
    }

    /// A 422 that is NOT the missing-ref message (a protected ref, a
    /// validation failure) is a real failure — the cascade fail-safes.
    #[tokio::test]
    async fn delete_ref_maps_a_foreign_422_to_an_error() {
        use crate::tests_mock::MockHttpClient;

        let mock = MockHttpClient::new().on(
            HttpMethod::Delete,
            "/repos/acme/widgets/git/refs/heads/fabro/run/x",
            422,
            r#"{"message":"Validation Failed"}"#,
        );

        let error = delete_ref_with_client(
            &mock,
            "https://api.github.com",
            "test-token",
            "acme",
            "widgets",
            "fabro/run/x",
        )
        .await
        .expect_err("a foreign 422 is a failure");

        assert!(
            error.to_string().contains("Unexpected status 422"),
            "the error names the status: {error:#}"
        );
    }

    /// A forge outage (5xx) is a failure — the delete cascade refuses
    /// and the run stays until the forge answers.
    #[tokio::test]
    async fn delete_ref_maps_a_forge_outage_to_an_error() {
        use crate::tests_mock::MockHttpClient;

        let mock = MockHttpClient::new().on(
            HttpMethod::Delete,
            "/repos/acme/widgets/git/refs/heads/fabro/run/x",
            502,
            "bad gateway",
        );

        let error = delete_ref_with_client(
            &mock,
            "https://api.github.com",
            "test-token",
            "acme",
            "widgets",
            "fabro/run/x",
        )
        .await
        .expect_err("a 502 is a failure");

        assert!(
            error.to_string().contains("Unexpected status 502"),
            "the error names the status: {error:#}"
        );
    }
}
