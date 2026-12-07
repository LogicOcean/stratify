//! Azure App Configuration source.
//!
//! Reads key-values from an App Configuration store over its REST API,
//! authenticating with an Entra ID token. Available under the `azure` feature.

use crate::config::error::Error;
use crate::config::source::{nesting, Source};
use async_trait::async_trait;
use azure_core::credentials::TokenCredential;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// Scope requested for the App Configuration data plane.
const SCOPE: &str = "https://azconfig.io/.default";

/// REST API version. Pinned deliberately: a floating version would change the
/// response shape underneath a released crate.
const API_VERSION: &str = "1.0";

/// Separator App Configuration conventionally uses for hierarchy, following the
/// .NET configuration convention (`Database:Host`).
const DEFAULT_SEPARATOR: &str = ":";

/// The content type App Configuration stamps on a Key Vault reference.
///
/// Matched case-insensitively on the media type before any `;` parameters per
/// RFC 9110 (the store commonly appends `;charset=utf-8`).
const KEY_VAULT_REF_CONTENT_TYPE: &str = "application/vnd.microsoft.appconfig.keyvaultref+json";

/// Scope requested for the Key Vault data plane.
const KEY_VAULT_SCOPE: &str = "https://vault.azure.net/.default";

/// Key Vault REST API version for secret reads. Pinned for the same reason as
/// [`API_VERSION`].
const KEY_VAULT_API_VERSION: &str = "7.4";

/// Known Azure Key Vault and Managed HSM data-plane host suffixes.
///
/// Restricting Key Vault reference URIs to these suffixes (with a non-empty
/// vault subdomain before the leading dot) prevents a shared App Configuration
/// store from directing an Entra ID Key Vault bearer token to an arbitrary
/// HTTPS host.
const KEY_VAULT_HOST_SUFFIXES: [&str; 7] = [
    ".vault.azure.net",
    ".managedhsm.azure.net",
    ".vault.usgovcloudapi.net",
    ".managedhsm.usgovcloudapi.net",
    ".vault.azure.cn",
    ".managedhsm.azure.cn",
    ".vault.microsoftazure.de",
];

/// Default timeout for a single HTTP request when no custom client is supplied.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Default upper bound on `@nextLink` pages fetched in one load.
const DEFAULT_MAX_PAGES: usize = 100;

/// Default number of retry attempts after a transient HTTP or transport failure.
const DEFAULT_MAX_RETRIES: u32 = 3;

/// Initial backoff delay before the first retry, doubling per attempt.
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(800);

/// Upper bound on any single retry wait so high retry counts or large
/// `Retry-After` headers cannot overflow or stall indefinitely.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Maximum bytes accepted for a single JSON response body (16 MiB).
const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Maximum bytes read from an HTTP error body before truncating for logs and
/// error messages (4 KiB).
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;

/// One key-value as returned by the App Configuration API.
#[derive(Deserialize)]
struct KeyValue {
    key: String,
    /// Absent for a key with no value, which the API permits.
    #[serde(default)]
    value: Option<String>,
    /// Distinguishes a plain value from a Key Vault reference.
    #[serde(default)]
    content_type: Option<String>,
}

/// The body of a Key Vault reference: `{"uri": "https://…/secrets/name"}`.
#[derive(Deserialize)]
struct KeyVaultReference {
    uri: String,
}

/// The part of a Key Vault secret response this source reads.
#[derive(Deserialize)]
struct KeyVaultSecret {
    value: String,
}

/// A page of key-values, with an optional link to the next.
#[derive(Deserialize)]
struct KeyValuePage {
    #[serde(default)]
    items: Vec<KeyValue>,
    /// App Configuration paginates; this is the continuation link.
    #[serde(rename = "@nextLink", default)]
    next_link: Option<String>,
}

/// Local case-insensitive key selector applied before Key Vault resolution and
/// hierarchical nesting.
enum KeyFilter {
    /// Retain every key returned by the store.
    All,
    /// Retain only keys whose ASCII-lowercased name is in this set.
    Keys(HashSet<String>),
    /// Retain only keys whose ASCII-lowercased name starts with this prefix.
    Prefix(String),
}

impl KeyFilter {
    fn matches(&self, key: &str) -> bool {
        match self {
            Self::All => true,
            Self::Keys(allowed) => allowed.contains(&key.to_ascii_lowercase()),
            Self::Prefix(prefix) => key.to_ascii_lowercase().starts_with(prefix),
        }
    }
}

/// Classification of one HTTP request failure for retry decisions.
enum RequestFailure {
    /// Worth another attempt: transport/timeout error or `408`/`429`/`5xx`,
    /// with an optional server-supplied retry delay (`Retry-After`).
    Transient {
        error: Error,
        retry_after: Option<Duration>,
    },
    /// Non-retryable client or response-parsing error.
    Fatal(Error),
}

/// Whether an item is a Key Vault reference rather than a plain value.
fn is_key_vault_ref(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|ct| ct.split(';').next())
        .map(str::trim)
        .is_some_and(|media_type| media_type.eq_ignore_ascii_case(KEY_VAULT_REF_CONTENT_TYPE))
}

/// Whether an HTTP status warrants a retry.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// Whether `url` embeds a username or password.
fn has_embedded_credentials(url: &reqwest::Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// Exponential backoff delay for retry `attempt` (`0`-based), capped at
/// [`MAX_RETRY_DELAY`].
fn exponential_retry_delay(attempt: u32) -> Duration {
    let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
    INITIAL_RETRY_DELAY
        .saturating_mul(factor)
        .min(MAX_RETRY_DELAY)
}

/// Parse an optional `retry-after-ms` or numeric `Retry-After` response header,
/// clamped to [`MAX_RETRY_DELAY`].
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_millis(ms).min(MAX_RETRY_DELAY));
    }
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_DELAY))
}

/// Format a URL for error messages without credentials, query parameters, or
/// fragments so secrets cannot leak into errors or logs.
fn redact_url(url: &reqwest::Url) -> String {
    let mut safe = url.clone();
    let _ = safe.set_username("");
    let _ = safe.set_password(None);
    safe.set_query(None);
    safe.set_fragment(None);
    safe.to_string()
}

/// Build an HTTP client with bounded timeout and redirects disabled so bearer
/// tokens cannot follow redirects to unexpected targets.
fn build_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("failed to build Azure HTTP client: {e}"))
}

/// Parse and validate the configured App Configuration endpoint URL.
///
/// Never echoes raw input on failure so accidentally embedded credentials or
/// query tokens cannot leak into error messages.
fn parse_endpoint(raw: &str) -> Result<reqwest::Url, Error> {
    if raw.contains('\\') || raw.trim() != raw {
        return Err(Error::Other(
            "App Configuration endpoint must not contain backslashes or surrounding whitespace"
                .to_string(),
        ));
    }
    let url = reqwest::Url::parse(raw).map_err(|e| {
        Error::Other(format!(
            "App Configuration endpoint is not a valid URL: {e}"
        ))
    })?;
    validate_endpoint_parts(&url)?;
    Ok(url)
}

fn validate_endpoint_parts(url: &reqwest::Url) -> Result<(), Error> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::Other(
            "App Configuration endpoint must use http or https".to_string(),
        ));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(Error::Other(
            "App Configuration endpoint must include a host".to_string(),
        ));
    }
    if has_embedded_credentials(url) {
        return Err(Error::Other(
            "App Configuration endpoint must not embed credentials".to_string(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Error::Other(
            "App Configuration endpoint must not include a query or fragment".to_string(),
        ));
    }
    Ok(())
}

/// Build the first `/kv` page URL directly from a validated endpoint URL.
fn build_first_page_url(
    endpoint: &reqwest::Url,
    label: Option<&str>,
) -> Result<reqwest::Url, Error> {
    let mut url = endpoint.clone();
    {
        let mut segments = url.path_segments_mut().map_err(|()| {
            Error::Other("App Configuration endpoint cannot be a base URL".to_string())
        })?;
        segments.pop_if_empty();
        segments.push("kv");
    }
    let mut query = format!("api-version={API_VERSION}");
    if let Some(label) = label {
        query.push_str("&label=");
        query.push_str(&urlencode(label));
    }
    url.set_query(Some(&query));
    Ok(url)
}

/// Resolve an App Configuration `@nextLink` against `endpoint` and enforce
/// same-origin, no embedded userinfo, and no URL fragments.
fn resolve_next_link(endpoint: &reqwest::Url, link: &str) -> Result<reqwest::Url, Error> {
    let resolved = endpoint.join(link).map_err(|e| {
        Error::Other(format!(
            "App Configuration @nextLink is not a valid URL: {e}"
        ))
    })?;
    if !matches!(resolved.scheme(), "http" | "https") || resolved.origin() != endpoint.origin() {
        return Err(Error::Other(
            "App Configuration @nextLink points outside the configured endpoint origin".to_string(),
        ));
    }
    if has_embedded_credentials(&resolved) {
        return Err(Error::Other(
            "App Configuration @nextLink must not embed credentials".to_string(),
        ));
    }
    if resolved.fragment().is_some() {
        return Err(Error::Other(
            "App Configuration @nextLink must not include a URL fragment".to_string(),
        ));
    }
    Ok(resolved)
}

/// Whether `host` is a subdomain of a known Azure Key Vault or Managed HSM
/// data-plane suffix.
fn is_azure_key_vault_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    KEY_VAULT_HOST_SUFFIXES.iter().any(|suffix| {
        lower
            .strip_suffix(suffix)
            .is_some_and(|prefix| !prefix.is_empty() && !prefix.ends_with('.'))
    })
}

fn validate_key_vault_scheme_and_host(
    key: &str,
    url: &reqwest::Url,
    allow_unrestricted_for_tests: bool,
) -> Result<(), Error> {
    let scheme_ok =
        url.scheme() == "https" || (allow_unrestricted_for_tests && url.scheme() == "http");
    if !scheme_ok {
        return Err(Error::Other(format!(
            "App Configuration key {key:?} Key Vault URI must use https"
        )));
    }
    let Some(host) = url.host_str().filter(|h| !h.is_empty()) else {
        return Err(Error::Other(format!(
            "App Configuration key {key:?} Key Vault URI must include a host"
        )));
    };
    if !allow_unrestricted_for_tests && !is_azure_key_vault_host(host) {
        return Err(Error::Other(format!(
            "App Configuration key {key:?} Key Vault URI host {host:?} is not a recognized Azure Key Vault host"
        )));
    }
    Ok(())
}

fn validate_key_vault_path_and_parts(key: &str, url: &reqwest::Url) -> Result<(), Error> {
    if has_embedded_credentials(url) || url.fragment().is_some() {
        return Err(Error::Other(format!(
            "App Configuration key {key:?} Key Vault URI must not contain credentials or a fragment"
        )));
    }
    let secret_path = url.path().strip_prefix("/secrets/");
    if secret_path.is_none_or(|rest| rest.is_empty() || rest.starts_with('/')) {
        return Err(Error::Other(format!(
            "App Configuration key {key:?} Key Vault URI path must target /secrets/<name>"
        )));
    }
    Ok(())
}

/// Validate a Key Vault reference URI and append `api-version` when absent.
fn build_key_vault_secret_url(
    key: &str,
    raw_uri: &str,
    allow_unrestricted_for_tests: bool,
) -> Result<reqwest::Url, Error> {
    let mut url = reqwest::Url::parse(raw_uri).map_err(|e| {
        Error::Other(format!(
            "App Configuration key {key:?} has an invalid Key Vault URI: {e}"
        ))
    })?;
    validate_key_vault_scheme_and_host(key, &url, allow_unrestricted_for_tests)?;
    validate_key_vault_path_and_parts(key, &url)?;
    let has_api_version = url
        .query_pairs()
        .any(|(name, _)| name.eq_ignore_ascii_case("api-version"));
    if !has_api_version {
        url.query_pairs_mut()
            .append_pair("api-version", KEY_VAULT_API_VERSION);
    }
    Ok(url)
}

/// Read an HTTP response body up to `max_bytes`, treating transport/timeout
/// interruptions as transient failures.
async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, RequestFailure> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| RequestFailure::Transient {
            error: Error::Other(format!("{context} body read failed: {e}")),
            retry_after: None,
        })?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(RequestFailure::Fatal(Error::Other(format!(
                "{context} response exceeded maximum size of {max_bytes} bytes"
            ))));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Read at most [`MAX_ERROR_BODY_BYTES`] of an error response body for
/// diagnostics without buffering unbounded upstream HTML or error payloads.
async fn read_error_snippet(mut response: reqwest::Response) -> String {
    let mut buf = Vec::new();
    let mut truncated = false;
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    let mut text = String::from_utf8_lossy(&buf).trim().to_string();
    if truncated {
        text.push_str("...");
    }
    text
}

/// Sleep for `delay` when non-zero using `azure_core`'s async runtime sleep.
async fn sleep_backoff(delay: Duration) {
    if delay.is_zero() {
        return;
    }
    if let Ok(azure_delay) = azure_core::time::Duration::try_from(delay) {
        azure_core::sleep::sleep(azure_delay).await;
    }
}

/// Azure App Configuration source.
///
/// Fetches key-values from an App Configuration store, optionally filtered by
/// label, key allowlist, or key prefix, and maps the keys into nested
/// configuration using the same rules as
/// [`EnvSource`](crate::config::source::EnvSource) — `Database:Host` becomes
/// `{"database": {"host": ...}}`.
///
/// # Security and Resilience
///
/// - The default HTTP client enforces a 10-second per-request timeout and
///   disables automatic HTTP redirects so bearer tokens are never forwarded.
/// - Pagination validates that every `@nextLink` resolves to the exact same
///   origin as the configured endpoint with no credentials or fragments,
///   rejects repeated URLs, and caps pages at `100` by default (configurable
///   via [`Self::with_max_pages`]).
/// - Transient failures (transport errors, mid-body drops, timeouts, `408`,
///   `429`, and `5xx`) are retried up to `3` times by default with capped
///   exponential backoff (honoring numeric `Retry-After` / `retry-after-ms`
///   headers, configurable via [`Self::with_max_retries`]); non-retryable
///   `4xx` responses and malformed JSON fail immediately.
/// - Key Vault references require `https://` URIs targeting a recognized Azure
///   Key Vault or Managed HSM host and `/secrets/<name>` path before any Entra
///   ID bearer token is transmitted.
///
/// # Credentials
///
/// The credential is supplied by the caller rather than chosen here, so that a
/// service can use a managed identity in Azure and a developer credential
/// locally without this crate deciding for it. Any
/// [`TokenCredential`] implementation works, which also makes the source
/// testable against a fake.
///
/// ```rust,no_run
/// # async fn _example() -> Result<(), Box<dyn std::error::Error>> {
/// use std::sync::Arc;
/// use stratify::config::source::AzureAppConfigSource;
/// // `azure_identity::ManagedIdentityCredential` in Azure,
/// // `azure_identity::DeveloperToolsCredential` on a workstation.
/// # let credential: Arc<dyn azure_core::credentials::TokenCredential> = todo!();
/// let source = AzureAppConfigSource::new(
///     "https://my-store.azconfig.io",
///     credential,
///     10,
/// )
/// .with_label("production")
/// .with_key_prefix("App:");
/// # Ok(()) }
/// ```
pub struct AzureAppConfigSource {
    endpoint: String,
    credential: Arc<dyn TokenCredential>,
    label: Option<String>,
    separator: String,
    priority: u32,
    client: Result<reqwest::Client, String>,
    resolve_key_vault: bool,
    key_filter: KeyFilter,
    ignore_blank_values: bool,
    max_pages: usize,
    max_retries: u32,
    retry_delay_fn: fn(u32) -> Duration,
    #[cfg(test)]
    allow_unrestricted_key_vault_for_tests: bool,
}

impl AzureAppConfigSource {
    /// Create a source for an App Configuration store.
    ///
    /// `endpoint` is the store URL, for example `https://my-store.azconfig.io`.
    /// A trailing slash is accepted and normalised away.
    ///
    /// `priority` follows the crate convention: lower numbers win.
    pub fn new(
        endpoint: impl Into<String>,
        credential: Arc<dyn TokenCredential>,
        priority: u32,
    ) -> Self {
        Self {
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            credential,
            label: None,
            separator: DEFAULT_SEPARATOR.to_string(),
            priority,
            client: build_http_client(DEFAULT_REQUEST_TIMEOUT),
            resolve_key_vault: false,
            key_filter: KeyFilter::All,
            ignore_blank_values: false,
            max_pages: DEFAULT_MAX_PAGES,
            max_retries: DEFAULT_MAX_RETRIES,
            retry_delay_fn: exponential_retry_delay,
            #[cfg(test)]
            allow_unrestricted_key_vault_for_tests: false,
        }
    }

    /// Resolve Key Vault references into the secrets they point at.
    ///
    /// App Configuration can hold a *reference* to a Key Vault secret instead
    /// of a value — the common enterprise setup, because the secret then lives
    /// under Key Vault's access control and rotation. Such a key's value is a
    /// JSON envelope naming the secret's URI, not the secret.
    ///
    /// Off by default, deliberately: resolving widens this source's reach from
    /// one App Configuration store to every vault the references name, and a
    /// scope that grows silently is how a config library ends up reading
    /// secrets nobody asked it to. With this off, *encountering* a retained
    /// reference is an error naming the key — loud rather than a JSON envelope
    /// masquerading as a configuration value.
    ///
    /// Resolution reuses the credential this source was built with, so the
    /// identity needs the `Key Vault Secrets User` role (or equivalent) on
    /// each referenced vault. URIs must use `https://`, target a recognized
    /// Azure Key Vault or Managed HSM host suffix, and address `/secrets/<name>`.
    pub fn with_key_vault_resolution(mut self) -> Self {
        self.resolve_key_vault = true;
        self
    }

    /// Restrict loaded entries to an explicit set of keys, matched ASCII
    /// case-insensitively.
    ///
    /// Filtering runs locally after fetching pages and *before* Key Vault
    /// reference checks and hierarchical nesting, so unrelated keys and
    /// unrelated Key Vault references in a shared store are ignored. Azure App
    /// Configuration's server-side `key` filter is case-sensitive, so matching
    /// locally ensures mixed-case keys are never dropped.
    ///
    /// Replaces any prior [`Self::with_keys`] or [`Self::with_key_prefix`]
    /// filter.
    pub fn with_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.key_filter = KeyFilter::Keys(
            keys.into_iter()
                .map(|key| key.as_ref().to_ascii_lowercase())
                .collect(),
        );
        self
    }

    /// Restrict loaded entries to keys starting with `prefix`, matched ASCII
    /// case-insensitively.
    ///
    /// Filtering runs locally after fetching pages and *before* Key Vault
    /// reference checks and hierarchical nesting, so unrelated keys and
    /// unrelated Key Vault references in a shared store are ignored.
    ///
    /// Replaces any prior [`Self::with_keys`] or [`Self::with_key_prefix`]
    /// filter.
    pub fn with_key_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.key_filter = KeyFilter::Prefix(prefix.into().to_ascii_lowercase());
        self
    }

    /// Omit entries whose value is empty or contains only whitespace.
    ///
    /// Off by default to preserve backwards compatibility. Enable this when
    /// App Configuration is layered above another source (such as Key Vault)
    /// and blank placeholders in App Configuration must not shadow values from
    /// lower-priority layers; a later blank or null entry for the same key also
    /// clears an earlier label's value.
    pub fn ignore_blank_values(mut self) -> Self {
        self.ignore_blank_values = true;
        self
    }

    /// Override the maximum number of paginated pages fetched in a single load.
    ///
    /// Defaults to `100`. Values below `1` are clamped to `1`.
    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages.max(1);
        self
    }

    /// Override the maximum number of retries after transient HTTP or
    /// transport failures.
    ///
    /// Defaults to `3`. Pass `0` to disable retries and fail on the first
    /// error.
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Restrict the fetch to a single label, such as an environment name.
    ///
    /// Without this, every key-value in the store is fetched regardless of
    /// label, and later entries overwrite earlier ones in Azure listing order.
    /// Setting a label is the usual intent.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Override the hierarchy separator. Defaults to `:`.
    pub fn with_separator(mut self, separator: impl Into<String>) -> Self {
        self.separator = separator.into();
        self
    }

    /// Supply a pre-built HTTP client, for connection pooling or custom
    /// timeouts.
    ///
    /// Replacing the default client also replaces its 10-second timeout and
    /// redirect-blocking policy; custom clients should configure an explicit
    /// `.timeout(...)` and `.redirect(reqwest::redirect::Policy::none())` so
    /// bearer tokens are not forwarded on redirects.
    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = Ok(client);
        self
    }

    /// Send one authenticated GET request and deserialize JSON, classifying
    /// failures for retry handling.
    async fn get_json_once<T: DeserializeOwned>(
        &self,
        url: &reqwest::Url,
        token: &str,
        context: &str,
    ) -> Result<T, RequestFailure> {
        let client = self
            .client
            .as_ref()
            .map_err(|e| RequestFailure::Fatal(Error::Other(e.clone())))?;
        let response = client
            .get(url.as_str())
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| RequestFailure::Transient {
                error: Error::Other(format!("{context} request failed: {e}")),
                retry_after: None,
            })?;

        let status = response.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(response.headers());
            let body = read_error_snippet(response).await;
            let error = Error::Other(format!("{context} returned {status}: {body}"));
            return Err(if is_retryable_status(status) {
                RequestFailure::Transient { error, retry_after }
            } else {
                RequestFailure::Fatal(error)
            });
        }

        let bytes = read_bounded_bytes(response, MAX_JSON_BODY_BYTES, context).await?;
        serde_json::from_slice(&bytes).map_err(|e| {
            RequestFailure::Fatal(Error::Other(format!(
                "{context} response was not valid JSON: {e}"
            )))
        })
    }

    /// Execute an authenticated GET request with bounded exponential retries
    /// on transient failures.
    async fn get_json_with_retries<T: DeserializeOwned>(
        &self,
        url: &reqwest::Url,
        token: &str,
        context: &str,
    ) -> Result<T, Error> {
        let mut attempt = 0u32;
        loop {
            match self.get_json_once(url, token, context).await {
                Ok(parsed) => return Ok(parsed),
                Err(RequestFailure::Transient { error, retry_after })
                    if attempt < self.max_retries =>
                {
                    let delay = self.next_retry_delay(attempt, retry_after);
                    tracing::warn!(
                        context,
                        attempt = attempt + 1,
                        max_retries = self.max_retries,
                        delay_ms = delay.as_millis() as u64,
                        error = %error,
                        "transient Azure request failure, retrying"
                    );
                    sleep_backoff(delay).await;
                    attempt += 1;
                }
                Err(RequestFailure::Transient { error, .. } | RequestFailure::Fatal(error)) => {
                    return Err(error);
                }
            }
        }
    }

    fn next_retry_delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let base_delay = (self.retry_delay_fn)(attempt);
        match retry_after {
            Some(hint) if !base_delay.is_zero() => hint,
            _ => base_delay,
        }
    }

    /// Fetch one referenced secret from Key Vault.
    async fn resolve_secret(
        &self,
        key: &str,
        envelope: &str,
        token: &str,
    ) -> Result<String, Error> {
        let reference: KeyVaultReference = serde_json::from_str(envelope).map_err(|e| {
            Error::Other(format!(
                "App Configuration key {key:?} is a Key Vault reference with an unreadable envelope: {e}"
            ))
        })?;

        #[cfg(test)]
        let allow_unrestricted = self.allow_unrestricted_key_vault_for_tests;
        #[cfg(not(test))]
        let allow_unrestricted = false;

        let url = build_key_vault_secret_url(key, &reference.uri, allow_unrestricted)?;
        let context = format!("Key Vault for {key:?} ({})", redact_url(&url));
        let secret: KeyVaultSecret = self.get_json_with_retries(&url, token, &context).await?;
        Ok(secret.value)
    }

    /// Replace every Key Vault reference in `items` with its secret, or reject
    /// the first reference when resolution is off.
    async fn resolve_references(&self, items: &mut [KeyValue]) -> Result<(), Error> {
        let Some(first_key) = items
            .iter()
            .find(|kv| is_key_vault_ref(kv.content_type.as_deref()))
            .map(|kv| kv.key.as_str())
        else {
            return Ok(());
        };

        if !self.resolve_key_vault {
            return Err(Error::Other(format!(
                "App Configuration key {first_key:?} is a Key Vault reference, and resolution \
                 is not enabled on this source; call with_key_vault_resolution() to \
                 resolve references, or store the value directly"
            )));
        }

        let has_envelope = items
            .iter()
            .any(|kv| is_key_vault_ref(kv.content_type.as_deref()) && kv.value.is_some());
        if !has_envelope {
            return Ok(());
        }

        // One vault token covers every reference: the scope is the data
        // plane, not a single vault.
        let token = self
            .credential
            .get_token(&[KEY_VAULT_SCOPE], None)
            .await
            .map_err(|e| {
                Error::Other(format!(
                    "could not acquire an Entra ID token for {KEY_VAULT_SCOPE}: {e}"
                ))
            })?;

        for kv in items
            .iter_mut()
            .filter(|kv| is_key_vault_ref(kv.content_type.as_deref()))
        {
            if let Some(envelope) = kv.value.as_deref() {
                let resolved = self
                    .resolve_secret(&kv.key, envelope, token.token.secret())
                    .await?;
                kv.value = Some(resolved);
            }
        }
        Ok(())
    }

    /// Fetch every page, following same-origin `@nextLink` values within
    /// configured cycle and page bounds.
    async fn fetch_all(
        &self,
        endpoint: &reqwest::Url,
        token: &str,
    ) -> Result<Vec<KeyValue>, Error> {
        let mut next = Some(build_first_page_url(endpoint, self.label.as_deref())?);
        let mut visited = HashSet::new();
        let mut collected = Vec::new();
        let mut pages = 0usize;

        while let Some(url) = next {
            if !visited.insert(url.as_str().to_string()) {
                return Err(Error::Other(format!(
                    "App Configuration pagination repeated URL {}",
                    redact_url(&url)
                )));
            }
            pages += 1;
            if pages > self.max_pages {
                return Err(Error::Other(format!(
                    "App Configuration pagination exceeded {} pages",
                    self.max_pages
                )));
            }

            let page: KeyValuePage = self
                .get_json_with_retries(&url, token, "App Configuration")
                .await?;
            collected.extend(page.items);

            next = match page.next_link {
                Some(link) if !link.trim().is_empty() => Some(resolve_next_link(endpoint, &link)?),
                _ => None,
            };
        }

        Ok(collected)
    }

    /// Convert fetched key-values into the flat, dot-delimited form the shared
    /// nesting helper expects.
    ///
    /// By default (`ignore_blank_values == false`), keys with `value: None` are
    /// skipped without removing earlier entries (preserving 1.1.0 behavior).
    /// When `ignore_blank_values` is enabled, blank or `None` values omit and
    /// clear earlier entries for the same normalized key so lower-priority
    /// layers are not shadowed.
    fn to_flat(&self, items: Vec<KeyValue>) -> HashMap<String, String> {
        let mut flat = HashMap::new();
        for kv in items {
            let flat_key = kv.key.to_lowercase().replace(&self.separator, ".");
            if self.ignore_blank_values {
                match kv.value.filter(|v| !v.trim().is_empty()) {
                    Some(v) => {
                        flat.insert(flat_key, v);
                    }
                    None => {
                        flat.remove(&flat_key);
                    }
                }
            } else if let Some(v) = kv.value {
                flat.insert(flat_key, v);
            }
        }
        flat
    }
}

/// Percent-encode the characters that can appear in a label and break a query.
///
/// Deliberately minimal rather than pulling a URL crate in for one parameter.
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[async_trait]
impl Source for AzureAppConfigSource {
    fn name(&self) -> &str {
        "azure_app_config"
    }

    fn priority(&self) -> u32 {
        self.priority
    }

    async fn load(&self) -> Result<Value, Error> {
        let endpoint = parse_endpoint(&self.endpoint)?;
        let token = self
            .credential
            .get_token(&[SCOPE], None)
            .await
            .map_err(|e| {
                Error::Other(format!(
                    "could not acquire an Entra ID token for {SCOPE}: {e}"
                ))
            })?;

        let mut items = self.fetch_all(&endpoint, token.token.secret()).await?;
        items.retain(|kv| self.key_filter.matches(&kv.key));
        self.resolve_references(&mut items).await?;
        tracing::debug!(
            endpoint = %redact_url(&endpoint),
            label = ?self.label,
            count = items.len(),
            "loaded key-values from Azure App Configuration"
        );
        nesting::dot_keys_to_json(self.to_flat(items).iter())
    }
}

#[cfg(test)]
#[path = "azure_source_tests.rs"]
mod tests;
