//! BigQuery credentials and the non-secret execution context that caches are keyed by.
//!
//! Credentials are found in this order of preference:
//!
//! 1. an explicit token ([`Authenticator::with_token`]);
//! 2. `BQ_ACCESS_TOKEN` (an OAuth access token, read fresh on every call);
//! 3. `GOOGLE_APPLICATION_CREDENTIALS_JSON` (the contents of a credentials file);
//! 4. `GOOGLE_APPLICATION_CREDENTIALS` (the path of one);
//! 5. the Application Default Credentials file `gcloud auth application-default login` writes
//!    (`$CLOUDSDK_CONFIG`, else `%APPDATA%\gcloud` or `~/.config/gcloud`);
//! 6. `gcloud auth print-access-token`, only when no credentials file exists at all.
//!
//! A credentials file holds either an `authorized_user` (its refresh token is exchanged at
//! Google's token endpoint through the injectable [`BqTransport`]) or a `service_account` key.
//! A service account's JWT assertion is signed with RS256 by the built-in, pure-Rust
//! `crate::rs256::RsaJwtSigner` (PKCS#8 or PKCS#1 PEM keys; the `rs256` feature, which the
//! crate's defaults and `reqwest-transport` turn on), so a service-account JSON key in
//! `GOOGLE_APPLICATION_CREDENTIALS` works with no extra setup. [`Authenticator::with_signer`]
//! replaces the signer (an HSM, a KMS), and [`Authenticator::without_signer`] refuses
//! service-account keys altogether with a message naming the alternatives, rather than quietly
//! using some other account's gcloud login.
//! Both credential types use Google's OAuth token endpoint. If the credentials specify a
//! `token_uri`, it must match that endpoint.
//!
//! [`ExecutionContext`] hashes the project, the configured location and the principal (a service
//! account's e-mail, or the `account` of a user credential) into a cache namespace. Tokens and
//! private keys are compared only in memory to notice a change of credentials. They are never
//! hashed, logged or written anywhere. An opaque token, or credentials with no identifiable
//! principal, get a random namespace for this process, so they can never reuse what another
//! process saved.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Value};
use thiserror::Error;

use crate::env::{home_dir, non_empty, EnvSource, ProcessEnv};
use crate::settings::{execution_location, StateStore};
use crate::transport::{BqTransport, OAUTH_TOKEN_URL};
use crate::util::{lock, py_json_dumps, system_clock, Clock};

/// The OAuth scope every BigQuery feature here needs: read-only.
pub const BIGQUERY_READONLY_SCOPE: &str = "https://www.googleapis.com/auth/bigquery.readonly";
/// An access token is reused for at most this long.
pub const TOKEN_CACHE_SECONDS: f64 = 1800.0;
/// Refresh this long before Google says a token expires.
const EXPIRY_MARGIN_SECONDS: f64 = 60.0;

pub const ENV_ACCESS_TOKEN: &str = "BQ_ACCESS_TOKEN";
pub const ENV_CREDENTIALS_JSON: &str = "GOOGLE_APPLICATION_CREDENTIALS_JSON";
pub const ENV_CREDENTIALS_FILE: &str = "GOOGLE_APPLICATION_CREDENTIALS";
pub const ADC_FILE_NAME: &str = "application_default_credentials.json";

const SERVICE_ACCOUNT_NEEDS_SIGNER: &str = "service account keys are turned off for this \
authenticator (it has no RS256 signer: none was supplied, or kumosql-bq was built without its \
rs256 feature); set BQ_ACCESS_TOKEN (for example from \
'gcloud auth print-access-token') or run 'gcloud auth application-default login'";

// ------------------------------------------------------------------------------ secrets

/// A secret string whose `Debug` output never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret itself. Only send it in an `Authorization` header.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

// ------------------------------------------------------------------------------- errors

/// Credentials were missing, malformed, unsupported, or could not be refreshed. The message
/// never contains a token, a refresh token or a key.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuthError {
    #[error("no BigQuery credentials: set BQ_ACCESS_TOKEN, configure a service account, or run 'gcloud auth application-default login'")]
    NoCredentials,
    #[error("could not load {origin} credentials: {reason}")]
    Invalid {
        origin: CredentialSource,
        reason: String,
    },
    #[error("{0}")]
    Unsupported(String),
    #[error("could not refresh {origin} credentials: {reason}")]
    Refresh {
        origin: CredentialSource,
        reason: String,
    },
}

// ------------------------------------------------------------------------------ sources

/// Where a token came from (never the token itself).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    Explicit,
    EnvToken,
    CredentialsJson,
    CredentialsFile,
    DefaultAdc,
    GcloudCli,
}

impl std::fmt::Display for CredentialSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Explicit => "explicit token",
            Self::EnvToken => "BQ_ACCESS_TOKEN",
            Self::CredentialsJson => "GOOGLE_APPLICATION_CREDENTIALS_JSON",
            Self::CredentialsFile => "GOOGLE_APPLICATION_CREDENTIALS",
            Self::DefaultAdc => "Application Default Credentials",
            Self::GcloudCli => "gcloud CLI",
        })
    }
}

/// An access token and where it came from.
#[derive(Debug, Clone)]
pub struct AccessToken {
    pub token: SecretString,
    pub source: CredentialSource,
    /// When Google said it expires (seconds since the epoch), if known.
    pub expires_at: Option<f64>,
}

/// Anything that can produce a bearer token for BigQuery.
pub trait TokenProvider: Send + Sync {
    fn token(&self) -> Result<String, AuthError>;

    /// How many new tokens were obtained so far (a count for logs, never a token).
    fn refreshes(&self) -> u64 {
        0
    }
}

/// A fixed token. An empty one counts as no credentials.
impl TokenProvider for str {
    fn token(&self) -> Result<String, AuthError> {
        if self.is_empty() {
            Err(AuthError::NoCredentials)
        } else {
            Ok(self.to_string())
        }
    }
}

impl TokenProvider for String {
    fn token(&self) -> Result<String, AuthError> {
        self.as_str().token()
    }
}

impl TokenProvider for SecretString {
    fn token(&self) -> Result<String, AuthError> {
        self.expose().token()
    }
}

impl<T: TokenProvider + ?Sized> TokenProvider for Arc<T> {
    fn token(&self) -> Result<String, AuthError> {
        (**self).token()
    }

    fn refreshes(&self) -> u64 {
        (**self).refreshes()
    }
}

// ------------------------------------------------------------------- injectable pieces

/// The built-in RS256 signer when the crate is built with the `rs256` feature, otherwise none
/// (service-account keys are then refused unless the caller supplies a signer).
fn default_signer() -> Option<Arc<dyn JwtSigner>> {
    #[cfg(feature = "rs256")]
    {
        Some(Arc::new(crate::rs256::RsaJwtSigner))
    }
    #[cfg(not(feature = "rs256"))]
    {
        None
    }
}

/// Signs a service-account JWT. `crate::rs256::RsaJwtSigner` (pure Rust, `rs256` feature) is the default; supply
/// another one (a hardware or cloud key service) with [`Authenticator::with_signer`]. The key
/// never leaves the call, and an error message must not contain any part of it.
pub trait JwtSigner: Send + Sync {
    /// RS256-sign `message` with the PEM (PKCS#8 or PKCS#1) `private_key`; return the raw
    /// signature.
    fn sign_rs256(&self, private_key: &str, message: &[u8]) -> Result<Vec<u8>, String>;
}

/// What a command printed and whether it succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
}

/// Runs the gcloud fallback; tests replace it so no process is started.
pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput, String>;
}

/// Runs real processes, with no stdin (so a prompt fails instead of waiting) and no console window.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput, String> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let output = command.output().map_err(|error| error.to_string())?;
        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        })
    }
}

/// A runner that never runs anything: the gcloud fallback is off.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCommands;

impl CommandRunner for NoCommands {
    fn run(&self, _program: &str, _args: &[&str]) -> Result<CommandOutput, String> {
        Err("running commands is turned off".to_string())
    }
}

/// The gcloud executable (`gcloud.cmd` on Windows, where it is a batch file).
pub const GCLOUD_PROGRAM: &str = if cfg!(windows) {
    "gcloud.cmd"
} else {
    "gcloud"
};

/// The default Application Default Credentials file for this environment.
pub fn default_adc_path(env: &dyn EnvSource) -> PathBuf {
    let base = non_empty(env, "CLOUDSDK_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            non_empty(env, "APPDATA")
                .map(PathBuf::from)
                .or_else(|| home_dir(env).map(|home| home.join(".config")))
                .unwrap_or_else(|| PathBuf::from(".config"))
                .join("gcloud")
        });
    base.join(ADC_FILE_NAME)
}

// ------------------------------------------------------------------------ located material

/// The credential material the environment points at. Held only in memory; compared to notice
/// when credentials change.
#[derive(Clone, PartialEq, Eq)]
enum Located {
    Explicit(SecretString),
    EnvToken(SecretString),
    Json {
        raw: SecretString,
        source: CredentialSource,
    },
    Gcloud,
}

fn locate(env: &dyn EnvSource, explicit: Option<&SecretString>) -> Result<Located, AuthError> {
    if let Some(token) = explicit {
        return Ok(Located::Explicit(token.clone()));
    }
    if let Some(token) = non_empty(env, ENV_ACCESS_TOKEN) {
        return Ok(Located::EnvToken(SecretString::new(token)));
    }
    if let Some(raw) = non_empty(env, ENV_CREDENTIALS_JSON) {
        return Ok(Located::Json {
            raw: SecretString::new(raw),
            source: CredentialSource::CredentialsJson,
        });
    }
    if let Some(path) = non_empty(env, ENV_CREDENTIALS_FILE) {
        let raw = std::fs::read_to_string(&path).map_err(|_| AuthError::Invalid {
            origin: CredentialSource::CredentialsFile,
            reason: "the file it names could not be read".to_string(),
        })?;
        return Ok(Located::Json {
            raw: SecretString::new(raw),
            source: CredentialSource::CredentialsFile,
        });
    }
    match std::fs::read_to_string(default_adc_path(env)) {
        Ok(raw) => Ok(Located::Json {
            raw: SecretString::new(raw),
            source: CredentialSource::DefaultAdc,
        }),
        Err(_) => Ok(Located::Gcloud),
    }
}

// ------------------------------------------------------------------------- authenticator

struct CachedToken {
    located: Located,
    token: SecretString,
    source: CredentialSource,
    valid_until: f64,
}

/// Finds credentials and hands out access tokens, reusing one until it ages out (at most
/// [`TOKEN_CACHE_SECONDS`]) or the credentials it came from change. Safe to share between threads;
/// concurrent callers wait for one refresh instead of each doing their own.
pub struct Authenticator {
    env: Arc<dyn EnvSource>,
    transport: Arc<dyn BqTransport>,
    commands: Arc<dyn CommandRunner>,
    signer: Option<Arc<dyn JwtSigner>>,
    explicit: Option<SecretString>,
    scope: String,
    clock: Clock,
    cached: Mutex<Option<CachedToken>>,
    refreshes: AtomicU64,
}

impl std::fmt::Debug for Authenticator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authenticator")
            .field("scope", &self.scope)
            .field("explicit", &self.explicit.is_some())
            .field("signer", &self.signer.is_some())
            .field("refreshes", &self.refreshes.load(Ordering::Relaxed))
            .finish()
    }
}

impl Authenticator {
    /// Credentials from the process environment, exchanging refresh tokens through `transport`,
    /// with the gcloud fallback on.
    pub fn new(transport: Arc<dyn BqTransport>) -> Self {
        Self {
            env: Arc::new(ProcessEnv),
            transport,
            commands: Arc::new(SystemCommandRunner),
            signer: default_signer(),
            explicit: None,
            scope: BIGQUERY_READONLY_SCOPE.to_string(),
            clock: system_clock(),
            cached: Mutex::new(None),
            refreshes: AtomicU64::new(0),
        }
    }

    /// Read variables from `env` instead of the process environment.
    pub fn with_env(mut self, env: Arc<dyn EnvSource>) -> Self {
        self.env = env;
        self
    }

    /// Use this token before anything in the environment.
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        self.explicit = (!token.is_empty()).then(|| SecretString::new(token));
        self
    }

    /// Run the gcloud fallback through `commands`.
    pub fn with_commands(mut self, commands: Arc<dyn CommandRunner>) -> Self {
        self.commands = commands;
        self
    }

    /// Turn the gcloud fallback off.
    pub fn without_gcloud(self) -> Self {
        self.with_commands(Arc::new(NoCommands))
    }

    /// Sign service-account JWTs with `signer` instead of the built-in RS256 signer.
    pub fn with_signer(mut self, signer: Arc<dyn JwtSigner>) -> Self {
        self.signer = Some(signer);
        self
    }

    /// Refuse service-account keys: no JWT is signed, and a service-account credential fails
    /// with [`AuthError::Unsupported`] naming the alternatives.
    pub fn without_signer(mut self) -> Self {
        self.signer = None;
        self
    }

    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = scope.into();
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// A token from the first source that has one, without the cache.
    pub fn resolve(&self) -> Result<AccessToken, AuthError> {
        let located = locate(&*self.env, self.explicit.as_ref())?;
        self.fetch(&located)
    }

    /// The source a token would come from now, without fetching one (`None` when even the
    /// gcloud fallback would be asked).
    pub fn current_source(&self) -> Result<Option<CredentialSource>, AuthError> {
        Ok(match locate(&*self.env, self.explicit.as_ref())? {
            Located::Explicit(_) => Some(CredentialSource::Explicit),
            Located::EnvToken(_) => Some(CredentialSource::EnvToken),
            Located::Json { source, .. } => Some(source),
            Located::Gcloud => None,
        })
    }

    /// The source of the cached token, if one is cached.
    pub fn cached_source(&self) -> Option<CredentialSource> {
        lock(&self.cached).as_ref().map(|cached| cached.source)
    }

    /// Forget the cached token.
    pub fn clear(&self) {
        *lock(&self.cached) = None;
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn fetch(&self, located: &Located) -> Result<AccessToken, AuthError> {
        match located {
            Located::Explicit(token) => Ok(AccessToken {
                token: token.clone(),
                source: CredentialSource::Explicit,
                expires_at: None,
            }),
            Located::EnvToken(token) => Ok(AccessToken {
                token: token.clone(),
                source: CredentialSource::EnvToken,
                expires_at: None,
            }),
            Located::Json { raw, source } => self.token_from_credentials(raw.expose(), *source),
            Located::Gcloud => self.token_from_gcloud(),
        }
    }

    fn token_from_credentials(
        &self,
        raw: &str,
        source: CredentialSource,
    ) -> Result<AccessToken, AuthError> {
        let invalid = |reason: &str| AuthError::Invalid {
            origin: source,
            reason: reason.to_string(),
        };
        let info: Value = serde_json::from_str(raw).map_err(|_| invalid("not valid JSON"))?;
        match info.get("type").and_then(Value::as_str) {
            Some("authorized_user") => self.refresh_authorized_user(&info, source),
            Some("service_account") => self.service_account_token(&info, source),
            Some(other) => Err(AuthError::Unsupported(format!(
                "{source} holds '{other}' credentials, which are not supported; use an authorized \
                 user or service account, or set BQ_ACCESS_TOKEN"
            ))),
            None => Err(invalid("the credentials have no type")),
        }
    }

    fn refresh_authorized_user(
        &self,
        info: &Value,
        source: CredentialSource,
    ) -> Result<AccessToken, AuthError> {
        let field = |name: &str| {
            info.get(name)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        let (Some(client_id), Some(client_secret), Some(refresh_token)) = (
            field("client_id"),
            field("client_secret"),
            field("refresh_token"),
        ) else {
            return Err(AuthError::Invalid {
                origin: source,
                reason:
                    "authorized-user credentials need client_id, client_secret and refresh_token"
                        .to_string(),
            });
        };
        validate_token_uri(info, source)?;
        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("refresh_token", refresh_token),
        ];
        self.exchange(&form, source)
    }

    fn service_account_token(
        &self,
        info: &Value,
        source: CredentialSource,
    ) -> Result<AccessToken, AuthError> {
        let Some(signer) = &self.signer else {
            return Err(AuthError::Unsupported(
                SERVICE_ACCOUNT_NEEDS_SIGNER.to_string(),
            ));
        };
        let field = |name: &str| {
            info.get(name)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        let (Some(email), Some(private_key)) = (field("client_email"), field("private_key")) else {
            return Err(AuthError::Invalid {
                origin: source,
                reason: "service account keys need client_email and private_key".to_string(),
            });
        };
        validate_token_uri(info, source)?;
        let now = self.now().floor() as u64;
        let mut header = json!({"alg": "RS256", "typ": "JWT"});
        if let Some(key_id) = field("private_key_id") {
            header["kid"] = json!(key_id);
        }
        let claims = json!({
            "iss": email,
            "scope": self.scope,
            "aud": OAUTH_TOKEN_URL,
            "iat": now,
            "exp": now + 3600,
        });
        let signing_input = format!(
            "{}.{}",
            base64url(header.to_string().as_bytes()),
            base64url(claims.to_string().as_bytes())
        );
        let signature = signer
            .sign_rs256(private_key, signing_input.as_bytes())
            .map_err(|why| AuthError::Invalid {
                origin: source,
                reason: sign_failure(&why),
            })?;
        let assertion = format!("{signing_input}.{}", base64url(&signature));
        let form = [
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", assertion.as_str()),
        ];
        self.exchange(&form, source)
    }

    fn exchange(
        &self,
        form: &[(&str, &str)],
        source: CredentialSource,
    ) -> Result<AccessToken, AuthError> {
        let refresh_error = |reason: String| AuthError::Refresh {
            origin: source,
            reason,
        };
        let form: Vec<(String, String)> = form
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        let headers = [(
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        )];
        let response = self
            .transport
            .post_form(OAUTH_TOKEN_URL, &headers, &form)
            // A caller-supplied transport's error may echo the credentials it received.
            .map_err(|_| {
                refresh_error(
                    "OAuth token exchange failed. Check the transport settings. \
                     For a custom reqwest client, use ReqwestTransport::with_client_builder."
                        .to_string(),
                )
            })?;
        let token = response
            .body
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty());
        let token = match token {
            Some(token) if (200..300).contains(&response.status) => token,
            _ => {
                // Only known codes are safe to show. An arbitrary error string may echo a secret.
                let code = response
                    .body
                    .get("error")
                    .and_then(Value::as_str)
                    .filter(|code| {
                        matches!(
                            *code,
                            "invalid_request"
                                | "invalid_client"
                                | "invalid_grant"
                                | "unauthorized_client"
                                | "unsupported_grant_type"
                                | "invalid_scope"
                                | "access_denied"
                                | "server_error"
                                | "temporarily_unavailable"
                        )
                    })
                    .map(|code| format!(" ({code})"))
                    .unwrap_or_default();
                return Err(refresh_error(format!(
                    "the token endpoint answered HTTP {}{code}",
                    response.status
                )));
            }
        };
        let expires_in = response.body.get("expires_in").and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        });
        Ok(AccessToken {
            token: SecretString::new(token),
            source,
            expires_at: expires_in.map(|seconds| self.now() + seconds),
        })
    }

    fn token_from_gcloud(&self) -> Result<AccessToken, AuthError> {
        let output = self
            .commands
            .run(GCLOUD_PROGRAM, &["auth", "print-access-token", "--quiet"])
            .map_err(|_| AuthError::NoCredentials)?;
        let token = output.stdout.trim();
        if !output.success || token.is_empty() || token.contains(char::is_whitespace) {
            return Err(AuthError::NoCredentials);
        }
        Ok(AccessToken {
            token: SecretString::new(token),
            source: CredentialSource::GcloudCli,
            expires_at: None,
        })
    }
}

impl TokenProvider for Authenticator {
    fn token(&self) -> Result<String, AuthError> {
        let located = locate(&*self.env, self.explicit.as_ref())?;
        if let Located::Explicit(token) | Located::EnvToken(token) = &located {
            // Fixed tokens are read fresh every time, as the Python catalog does.
            return Ok(token.expose().to_string());
        }
        let mut cached = lock(&self.cached);
        let now = self.now();
        if let Some(entry) = cached.as_ref() {
            if entry.located == located && now < entry.valid_until {
                return Ok(entry.token.expose().to_string());
            }
        }
        let fresh = self.fetch(&located)?;
        self.refreshes.fetch_add(1, Ordering::Relaxed);
        let lifetime = fresh
            .expires_at
            .map(|at| (at - now - EXPIRY_MARGIN_SECONDS).min(TOKEN_CACHE_SECONDS))
            .unwrap_or(TOKEN_CACHE_SECONDS)
            .max(0.0);
        let token = fresh.token.expose().to_string();
        *cached = Some(CachedToken {
            located,
            token: fresh.token,
            source: fresh.source,
            valid_until: now + lifetime,
        });
        Ok(token)
    }

    fn refreshes(&self) -> u64 {
        self.refreshes.load(Ordering::Relaxed)
    }
}

/// Check the endpoint recorded in the credentials before exchanging or signing them.
fn validate_token_uri(info: &Value, source: CredentialSource) -> Result<(), AuthError> {
    match info.get("token_uri") {
        None => Ok(()),
        Some(Value::String(uri)) if uri == OAUTH_TOKEN_URL => Ok(()),
        Some(_) => Err(AuthError::Invalid {
            origin: source,
            reason: format!("token_uri must be {OAUTH_TOKEN_URL}"),
        }),
    }
}

/// Base64url without padding (JWT encoding).
/// Why signing failed, with the signer's own words only when they cannot be key material.
fn sign_failure(why: &str) -> String {
    let base = "the private key could not sign the token request";
    let safe = !why.is_empty()
        && why.len() <= 160
        && !why.contains("-----")
        && why.split_whitespace().all(|word| word.len() <= 24);
    if safe {
        format!("{base}: {why}")
    } else {
        base.to_string()
    }
}

fn base64url(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

// ---------------------------------------------------------------------- execution context

/// What the environment's credentials look like, held only in memory.
#[derive(Clone, PartialEq, Eq)]
enum Signal {
    Token(SecretString),
    Credentials {
        path: Option<String>,
        raw: SecretString,
        cloud_project: Option<String>,
    },
}

/// The credential signal and the principal it names (empty when none), as the Python
/// `query_context._credential_signal` computes them.
fn credential_signal(env: &dyn EnvSource) -> (Signal, String) {
    if let Some(token) = non_empty(env, ENV_ACCESS_TOKEN) {
        return (Signal::Token(SecretString::new(token)), String::new());
    }
    let mut raw = non_empty(env, ENV_CREDENTIALS_JSON);
    let mut path = non_empty(env, ENV_CREDENTIALS_FILE);
    if raw.is_none() {
        let file = path
            .get_or_insert_with(|| default_adc_path(env).to_string_lossy().into_owned())
            .clone();
        raw = Some(std::fs::read_to_string(file).unwrap_or_default());
    }
    let raw = raw.unwrap_or_default();
    let info: Value =
        serde_json::from_str(if raw.is_empty() { "{}" } else { &raw }).unwrap_or(Value::Null);
    let identity = info
        .get("client_email")
        .filter(|value| value.as_str().is_some_and(|text| !text.is_empty()))
        .or_else(|| info.get("account"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty());
    let principal = match identity {
        Some(identity) => py_json_dumps(&json!([
            identity,
            info.get("private_key_id").cloned().unwrap_or(Value::Null),
            info.get("client_id").cloned().unwrap_or(Value::Null),
        ])),
        None => String::new(),
    };
    let signal = Signal::Credentials {
        path,
        raw: SecretString::new(raw),
        cloud_project: env.var("GOOGLE_CLOUD_PROJECT"),
    };
    (signal, principal)
}

struct ContextState {
    signals: Option<Signal>,
    generation: String,
}

/// Non-secret cache namespaces for the active BigQuery execution context.
pub struct ExecutionContext {
    env: Arc<dyn EnvSource>,
    state: StateStore,
    anonymous: String,
    inner: Mutex<ContextState>,
}

impl std::fmt::Debug for ExecutionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionContext")
            .field("state", &self.state)
            .finish()
    }
}

impl ExecutionContext {
    pub fn new(env: Arc<dyn EnvSource>, state: StateStore) -> Self {
        Self {
            env,
            state,
            anonymous: uuid::Uuid::new_v4().simple().to_string(),
            inner: Mutex::new(ContextState {
                signals: None,
                generation: String::new(),
            }),
        }
    }

    /// The process-wide context over the real environment and the default `state.json`.
    pub fn process() -> &'static ExecutionContext {
        static PROCESS: OnceLock<ExecutionContext> = OnceLock::new();
        PROCESS.get_or_init(|| {
            ExecutionContext::new(Arc::new(ProcessEnv), StateStore::default_location())
        })
    }

    /// The configured BigQuery location (`bigquery.location`), or `""`.
    pub fn execution_location(&self) -> String {
        execution_location(&self.state)
    }

    /// A SHA-256 hex namespace for `project`, the configured location and the principal, plus a
    /// random generation that changes whenever the credential material does.
    pub fn execution_context(&self, project: &str) -> String {
        let (signals, principal) = credential_signal(&*self.env);
        let identity = {
            let mut state = lock(&self.inner);
            if state
                .signals
                .as_ref()
                .is_some_and(|previous| *previous != signals)
            {
                state.generation = uuid::Uuid::new_v4().simple().to_string();
            }
            state.signals = Some(signals);
            // Unknown identities are scoped to this process; known ones also rotate when the
            // credential material changes in process.
            let who = if principal.is_empty() {
                &self.anonymous
            } else {
                &principal
            };
            format!("{who}:{}", state.generation)
        };
        let location = self.execution_location().to_lowercase();
        kumosql_core::redact::sha256_hex(&py_json_dumps(&json!([project, location, identity])))
    }
}

/// [`ExecutionContext::execution_context`] of the process-wide context.
pub fn execution_context(project: &str) -> String {
    ExecutionContext::process().execution_context(project)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;
    use crate::transport::{HttpMethod, MockTransport};
    use crate::util::ManualClock;
    use std::sync::atomic::AtomicUsize;

    struct FakeGcloud {
        output: Result<CommandOutput, String>,
        calls: AtomicUsize,
    }

    impl FakeGcloud {
        fn printing(token: &str) -> Arc<Self> {
            Arc::new(Self {
                output: Ok(CommandOutput {
                    success: true,
                    stdout: format!("{token}\n"),
                }),
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl CommandRunner for FakeGcloud {
        fn run(&self, program: &str, args: &[&str]) -> Result<CommandOutput, String> {
            assert_eq!(program, GCLOUD_PROGRAM);
            assert_eq!(args, ["auth", "print-access-token", "--quiet"]);
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.output.clone()
        }
    }

    struct FakeSigner;

    impl JwtSigner for FakeSigner {
        fn sign_rs256(&self, private_key: &str, message: &[u8]) -> Result<Vec<u8>, String> {
            assert_eq!(
                private_key,
                "-----BEGIN PRIVATE KEY-----\nk\n-----END PRIVATE KEY-----\n"
            );
            assert!(std::str::from_utf8(message).unwrap().contains('.'));
            Ok(vec![0xfb, 0xff])
        }
    }

    /// An environment with no credentials at all: the ADC path points into an empty temp folder.
    fn empty_env(dir: &tempfile::TempDir) -> MapEnv {
        MapEnv::new().with("CLOUDSDK_CONFIG", dir.path().to_string_lossy())
    }

    fn authorized_user() -> String {
        json!({
            "type": "authorized_user",
            "client_id": "cid.apps.googleusercontent.com",
            "client_secret": "csecret",
            "refresh_token": "1//refresh",
            "account": "analyst@example.com",
        })
        .to_string()
    }

    fn auth(env: MapEnv, transport: Arc<MockTransport>) -> Authenticator {
        Authenticator::new(transport)
            .with_env(Arc::new(env))
            .without_gcloud()
    }

    #[test]
    fn explicit_token_wins_over_everything() {
        let dir = tempfile::tempdir().unwrap();
        let env = empty_env(&dir).with(ENV_ACCESS_TOKEN, "from-env");
        let auth = auth(env, Arc::new(MockTransport::new())).with_token("explicit");
        let token = auth.resolve().unwrap();
        assert_eq!(token.token.expose(), "explicit");
        assert_eq!(token.source, CredentialSource::Explicit);
        assert_eq!(auth.token().unwrap(), "explicit");
    }

    #[test]
    fn env_token_is_read_fresh_each_time() {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(empty_env(&dir).with(ENV_ACCESS_TOKEN, "one"));
        let auth = Authenticator::new(Arc::new(MockTransport::new()))
            .with_env(env.clone())
            .without_gcloud();
        assert_eq!(auth.token().unwrap(), "one");
        env.set(ENV_ACCESS_TOKEN, "two");
        assert_eq!(auth.token().unwrap(), "two");
        assert_eq!(auth.refreshes(), 0);
    }

    #[test]
    fn authorized_user_json_is_exchanged_and_cached() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "ya29.fresh", "expires_in": 3599}),
        );
        let clock = ManualClock::new(1_000.0);
        let env = empty_env(&dir).with(ENV_CREDENTIALS_JSON, authorized_user());
        let auth = auth(env, mock.clone()).with_clock(clock.clock());
        assert_eq!(auth.token().unwrap(), "ya29.fresh");
        assert_eq!(auth.token().unwrap(), "ya29.fresh");
        assert_eq!(auth.refreshes(), 1);
        assert_eq!(
            auth.cached_source(),
            Some(CredentialSource::CredentialsJson)
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, OAUTH_TOKEN_URL);
        assert_eq!(requests[0].form_field("grant_type"), Some("refresh_token"));
        assert_eq!(requests[0].form_field("refresh_token"), Some("1//refresh"));
        assert_eq!(requests[0].form_field("client_secret"), Some("csecret"));

        clock.advance(TOKEN_CACHE_SECONDS + 1.0);
        auth.token().unwrap();
        assert_eq!(auth.refreshes(), 2);
    }

    #[test]
    fn short_lived_tokens_refresh_before_they_expire() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "short", "expires_in": "120"}),
        );
        let clock = ManualClock::new(0.0);
        let auth = auth(
            empty_env(&dir).with(ENV_CREDENTIALS_JSON, authorized_user()),
            mock,
        )
        .with_clock(clock.clock());
        auth.token().unwrap();
        clock.advance(59.0);
        auth.token().unwrap();
        assert_eq!(auth.refreshes(), 1);
        clock.advance(2.0);
        auth.token().unwrap();
        assert_eq!(auth.refreshes(), 2);
    }

    #[test]
    fn credentials_file_and_default_adc_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key.json");
        std::fs::write(&file, authorized_user()).unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "from-file"}),
        );
        let env = empty_env(&dir).with(ENV_CREDENTIALS_FILE, file.to_string_lossy());
        assert_eq!(
            auth(env, mock.clone()).resolve().unwrap().source,
            CredentialSource::CredentialsFile
        );

        std::fs::write(dir.path().join(ADC_FILE_NAME), authorized_user()).unwrap();
        let resolved = auth(empty_env(&dir), mock).resolve().unwrap();
        assert_eq!(resolved.source, CredentialSource::DefaultAdc);
        assert_eq!(resolved.token.expose(), "from-file");
    }

    #[test]
    fn json_variable_is_preferred_over_the_file_variable() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "a"}),
        );
        let env = empty_env(&dir)
            .with(ENV_CREDENTIALS_JSON, authorized_user())
            .with(
                ENV_CREDENTIALS_FILE,
                dir.path().join("missing.json").to_string_lossy(),
            );
        assert_eq!(
            auth(env, mock).resolve().unwrap().source,
            CredentialSource::CredentialsJson
        );
    }

    #[test]
    fn missing_credentials_file_is_an_error_not_a_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let env = empty_env(&dir).with(
            ENV_CREDENTIALS_FILE,
            dir.path().join("missing.json").to_string_lossy(),
        );
        let gcloud = FakeGcloud::printing("cli");
        let auth = auth(env, Arc::new(MockTransport::new())).with_commands(gcloud.clone());
        assert!(matches!(
            auth.resolve(),
            Err(AuthError::Invalid {
                origin: CredentialSource::CredentialsFile,
                ..
            })
        ));
        assert_eq!(gcloud.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn gcloud_is_the_last_resort() {
        let dir = tempfile::tempdir().unwrap();
        let gcloud = FakeGcloud::printing("ya29.cli");
        let auth =
            auth(empty_env(&dir), Arc::new(MockTransport::new())).with_commands(gcloud.clone());
        let token = auth.resolve().unwrap();
        assert_eq!(token.token.expose(), "ya29.cli");
        assert_eq!(token.source, CredentialSource::GcloudCli);
        assert_eq!(auth.current_source().unwrap(), None);
        auth.token().unwrap();
        auth.token().unwrap();
        assert_eq!(
            gcloud.calls.load(Ordering::SeqCst),
            2,
            "resolve once, then one cached token"
        );
    }

    #[test]
    fn no_credentials_anywhere() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth(empty_env(&dir), Arc::new(MockTransport::new()));
        assert_eq!(auth.token().unwrap_err(), AuthError::NoCredentials);
        let failing = Arc::new(FakeGcloud {
            output: Ok(CommandOutput {
                success: false,
                stdout: String::new(),
            }),
            calls: AtomicUsize::new(0),
        });
        let auth = auth.with_commands(failing);
        assert_eq!(auth.token().unwrap_err(), AuthError::NoCredentials);
    }

    #[test]
    fn refresh_failures_never_leak_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            400,
            json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
        );
        let auth = auth(
            empty_env(&dir).with(ENV_CREDENTIALS_JSON, authorized_user()),
            mock,
        );
        let message = auth.token().unwrap_err().to_string();
        assert!(message.contains("invalid_grant"), "{message}");
        assert!(!message.contains("1//refresh"));
        assert!(!message.contains("csecret"));
        assert!(
            !message.contains("expired or revoked"),
            "only the OAuth error code is shown"
        );
        assert!(!format!("{auth:?}").contains("csecret"));
    }

    #[test]
    fn oauth_diagnostics_do_not_echo_transport_or_response_text() {
        let dir = tempfile::tempdir().unwrap();
        for transport_error in [false, true] {
            let mock = Arc::new(MockTransport::new());
            if transport_error {
                mock.fail(
                    HttpMethod::Post,
                    "/token",
                    crate::transport::TransportError::Connect("csecret".into()),
                );
            } else {
                mock.on(HttpMethod::Post, "/token", 400, json!({"error": "csecret"}));
            }
            let auth = auth(
                empty_env(&dir).with(ENV_CREDENTIALS_JSON, authorized_user()),
                mock,
            );
            let err = auth.resolve().unwrap_err();
            assert!(matches!(err, AuthError::Refresh { .. }));
            assert!(!format!("{err:?}").contains("csecret"));
            assert!(!err.to_string().contains("csecret"));
        }
    }

    #[test]
    fn redirect_response_cannot_supply_an_access_token() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            307,
            json!({"access_token": "unexpected"}),
        );
        let auth = auth(
            empty_env(&dir).with(ENV_CREDENTIALS_JSON, authorized_user()),
            mock,
        );
        assert!(matches!(auth.resolve(), Err(AuthError::Refresh { .. })));
    }

    #[test]
    fn malformed_and_unsupported_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockTransport::new());
        let cases = [
            ("{not json", "not valid JSON"),
            (r#"{"type": "external_account"}"#, "not supported"),
            (r#"{"client_id": "x"}"#, "no type"),
            (
                r#"{"type": "authorized_user", "client_id": "x"}"#,
                "refresh_token",
            ),
            (
                r#"{"type": "authorized_user", "client_id": "a", "client_secret": "b", "refresh_token": "c", "token_uri": "http://evil.example/token"}"#,
                OAUTH_TOKEN_URL,
            ),
            (
                r#"{"type": "authorized_user", "client_id": "a", "client_secret": "b", "refresh_token": "c", "token_uri": 1}"#,
                OAUTH_TOKEN_URL,
            ),
            (
                r#"{"type": "authorized_user", "client_id": "a", "client_secret": "b", "refresh_token": "c", "token_uri": "https://other.example/token"}"#,
                OAUTH_TOKEN_URL,
            ),
            (
                r#"{"type": "service_account", "client_email": "sa@example.test", "private_key": "k", "token_uri": "https://oauth2.googleapis.com/other"}"#,
                OAUTH_TOKEN_URL,
            ),
        ];
        for (raw, expected) in cases {
            let env = empty_env(&dir).with(ENV_CREDENTIALS_JSON, raw);
            let message = auth(env, mock.clone()).resolve().unwrap_err().to_string();
            assert!(message.contains(expected), "{raw}: {message}");
        }
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn service_account_without_signer_is_refused_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let key = json!({"type": "service_account", "client_email": "sa@p.iam.gserviceaccount.com", "private_key": "k"});
        let gcloud = FakeGcloud::printing("someone-else");
        let auth = auth(
            empty_env(&dir).with(ENV_CREDENTIALS_JSON, key.to_string()),
            Arc::new(MockTransport::new()),
        )
        .with_commands(gcloud.clone())
        .without_signer();
        let error = auth.resolve().unwrap_err();
        assert!(matches!(error, AuthError::Unsupported(_)));
        assert!(error.to_string().contains("BQ_ACCESS_TOKEN"));
        assert_eq!(
            gcloud.calls.load(Ordering::SeqCst),
            0,
            "never switch to another account"
        );
    }

    #[test]
    fn default_signer_follows_the_rs256_feature() {
        let auth = Authenticator::new(Arc::new(MockTransport::new()));
        assert_eq!(auth.signer.is_some(), cfg!(feature = "rs256"));
    }

    #[cfg(not(feature = "rs256"))]
    #[test]
    fn service_account_without_rs256_feature_is_refused_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let key = json!({"type": "service_account", "client_email": "sa@p.iam.gserviceaccount.com", "private_key": "secret-key-material"});
        let gcloud = FakeGcloud::printing("someone-else");
        let auth = auth(
            empty_env(&dir).with(ENV_CREDENTIALS_JSON, key.to_string()),
            Arc::new(MockTransport::new()),
        )
        .with_commands(gcloud.clone());
        let error = auth.resolve().unwrap_err();
        assert!(matches!(error, AuthError::Unsupported(_)));
        let message = error.to_string();
        assert!(message.contains("rs256 feature"));
        assert!(!message.contains("secret-key-material"));
        assert_eq!(gcloud.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn service_account_with_signer_sends_a_jwt_assertion() {
        let dir = tempfile::tempdir().unwrap();
        let key = json!({
            "type": "service_account",
            "client_email": "sa@p.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\nk\n-----END PRIVATE KEY-----\n",
            "private_key_id": "kid1",
            "token_uri": "https://oauth2.googleapis.com/token",
        });
        let mock = Arc::new(MockTransport::new());
        mock.on(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "sa-token", "expires_in": 3600}),
        );
        let auth = auth(
            empty_env(&dir).with(ENV_CREDENTIALS_JSON, key.to_string()),
            mock.clone(),
        )
        .with_signer(Arc::new(FakeSigner))
        .with_clock(ManualClock::new(1_700_000_000.0).clock());
        assert_eq!(auth.token().unwrap(), "sa-token");
        let request = &mock.requests()[0];
        assert_eq!(
            request.form_field("grant_type"),
            Some("urn:ietf:params:oauth:grant-type:jwt-bearer")
        );
        let assertion = request.form_field("assertion").unwrap();
        let parts: Vec<&str> = assertion.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[2], "-_8");
        let segment =
            |text: &str| -> Value { serde_json::from_slice(&base64url_decode(text)).unwrap() };
        assert_eq!(
            segment(parts[0]),
            json!({"alg": "RS256", "typ": "JWT", "kid": "kid1"})
        );
        assert_eq!(
            segment(parts[1]),
            json!({
                "iss": "sa@p.iam.gserviceaccount.com",
                "scope": BIGQUERY_READONLY_SCOPE,
                "aud": "https://oauth2.googleapis.com/token",
                "iat": 1_700_000_000u64,
                "exp": 1_700_003_600u64,
            })
        );
    }

    fn base64url_decode(text: &str) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let (mut bits, mut count, mut out) = (0u32, 0u32, Vec::new());
        for byte in text.bytes() {
            bits = (bits << 6) | ALPHABET.iter().position(|&a| a == byte).unwrap() as u32;
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
                bits &= (1 << count) - 1;
            }
        }
        out
    }

    #[test]
    fn cached_token_is_dropped_when_credentials_change() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockTransport::new());
        mock.on_once(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "first"}),
        );
        mock.on_once(
            HttpMethod::Post,
            "/token",
            200,
            json!({"access_token": "second"}),
        );
        let env = Arc::new(empty_env(&dir).with(ENV_CREDENTIALS_JSON, authorized_user()));
        let auth = Authenticator::new(mock)
            .with_env(env.clone())
            .without_gcloud();
        assert_eq!(auth.token().unwrap(), "first");
        env.set(
            ENV_CREDENTIALS_JSON,
            authorized_user().replace("analyst@example.com", "other@example.com"),
        );
        assert_eq!(auth.token().unwrap(), "second");
    }

    #[test]
    fn base64url_matches_rfc4648_vectors() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64url(&[0xfb, 0xff, 0xfe]), "-__-");
        assert_eq!(base64url_decode("Zm9vYmFy"), b"foobar");
    }

    #[test]
    fn default_adc_path_follows_gcloud() {
        let env = MapEnv::new().with("CLOUDSDK_CONFIG", "/cfg");
        assert_eq!(
            default_adc_path(&env),
            PathBuf::from("/cfg").join(ADC_FILE_NAME)
        );
        let env = MapEnv::new().with("APPDATA", "/appdata");
        assert_eq!(
            default_adc_path(&env),
            PathBuf::from("/appdata").join("gcloud").join(ADC_FILE_NAME)
        );
        let env = MapEnv::new()
            .with("HOME", "/home/u")
            .with("USERPROFILE", "/home/u");
        assert_eq!(
            default_adc_path(&env),
            PathBuf::from("/home/u")
                .join(".config")
                .join("gcloud")
                .join(ADC_FILE_NAME)
        );
    }

    #[test]
    fn secret_debug_is_redacted() {
        let secret = SecretString::new("ya29.secret");
        assert!(!format!("{secret:?}").contains("ya29"));
        let token = AccessToken {
            token: secret,
            source: CredentialSource::EnvToken,
            expires_at: None,
        };
        assert!(!format!("{token:?}").contains("ya29"));
    }

    // ------------------------------------------------------------------ execution context

    fn context(env: Arc<MapEnv>) -> ExecutionContext {
        ExecutionContext::new(env, StateStore::in_memory())
    }

    #[test]
    fn known_principal_gives_a_stable_cross_process_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(empty_env(&dir).with(
            ENV_CREDENTIALS_JSON,
            json!({"type": "service_account", "client_email": "sa@p.iam", "private_key_id": "k1", "client_id": "c1", "private_key": "SECRET"}).to_string(),
        ));
        let first = context(env.clone()).execution_context("proj");
        let second = context(env.clone()).execution_context("proj");
        assert_eq!(
            first, second,
            "two processes with the same account share a namespace"
        );
        assert_eq!(first.len(), 64);
        // The value the Python KumoSQL computes for the same inputs (no location, first generation).
        let identity = r#"["sa@p.iam", "k1", "c1"]:"#;
        let expected =
            kumosql_core::redact::sha256_hex(&py_json_dumps(&json!(["proj", "", identity])));
        assert_eq!(first, expected);
        assert_ne!(first, context(env).execution_context("other"));
    }

    #[test]
    fn opaque_tokens_get_a_per_process_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(empty_env(&dir).with(ENV_ACCESS_TOKEN, "ya29.opaque"));
        let one = context(env.clone());
        let two = context(env);
        assert_eq!(one.execution_context("p"), one.execution_context("p"));
        assert_ne!(one.execution_context("p"), two.execution_context("p"));
    }

    #[test]
    fn namespace_rotates_when_credentials_change() {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(empty_env(&dir).with(ENV_ACCESS_TOKEN, "token-a"));
        let ctx = context(env.clone());
        let before = ctx.execution_context("p");
        assert_eq!(before, ctx.execution_context("p"));
        env.set(ENV_ACCESS_TOKEN, "token-b");
        let after = ctx.execution_context("p");
        assert_ne!(before, after);
        assert_eq!(after, ctx.execution_context("p"));
    }

    #[test]
    fn location_is_part_of_the_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(empty_env(&dir).with(ENV_CREDENTIALS_JSON, authorized_user()));
        let state = StateStore::in_memory();
        let ctx = ExecutionContext::new(env, state.clone());
        let unset = ctx.execution_context("p");
        state
            .set_section("bigquery", json!({"location": "EU"}))
            .unwrap();
        assert_eq!(ctx.execution_location(), "EU");
        let eu = ctx.execution_context("p");
        assert_ne!(unset, eu);
        state
            .set_section("bigquery", json!({"location": "eu"}))
            .unwrap();
        assert_eq!(
            eu,
            ctx.execution_context("p"),
            "location compares case-insensitively"
        );
    }

    #[test]
    fn namespace_never_contains_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(empty_env(&dir).with(ENV_CREDENTIALS_JSON, authorized_user()));
        let namespace = context(env).execution_context("p");
        assert!(namespace.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!namespace.contains("refresh"));
    }
}
