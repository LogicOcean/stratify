# Design

## Context

`stratify` 1.1.0 provides `config::source::AzureAppConfigSource` under the optional `azure` feature (`azure_core` + `reqwest`), authenticating solely with a caller-supplied `Arc<dyn TokenCredential>` (see `docs/design.md` and `proposal.md`). In 1.1.0 it always loads every key in the store, builds an untimed `reqwest::Client::new()`, does not retry transient failures, follows arbitrary `http*` `@nextLink` URLs with the bearer token, has no pagination cycle or page cap, checks Key Vault reference `content_type` case-sensitively, and sends Key Vault bearer tokens to arbitrary `reference.uri` values.

`stratify` follows strict `1.x` SemVer compatibility, `#![forbid(unsafe_code)]`, `#![warn(missing_docs)]`, `#![warn(clippy::doc_markdown)]`, MSRV 1.88.0, `cargo-deny`, and zero logging/HTTP leakage into the default feature tree.

## Goals / Non-Goals

**Goals:**
- Make `AzureAppConfigSource` safe and resilient for multi-service enterprise App Configuration stores with strictly additive builder methods.
- Add zero new third-party crates (`reqwest::Url` and `azure_core::sleep::sleep` are already in the `azure` dependency tree).
- Cover every security guard, filter mode, pagination bound, and retry branch with fast offline HTTP tests against a loopback `tokio::net::TcpListener`.

**Non-Goals:**
- Supporting HMAC-SHA256 connection strings (deliberately excluded to keep `stratify` crypto-free and encourage Entra ID / Managed Identity).
- Changing `AzureAppConfigSource::new`'s infallible signature or altering default behavior for existing 1.1.0 callers who do not opt into new builders.
- Adding a standalone Key Vault source outside App Configuration Key Vault references.

## Decisions

### 1. Local case-insensitive key filtering (`with_keys` and `with_key_prefix`)
- **Decision**: Add `enum KeyFilter { All, Keys(HashSet<String>), Prefix(String) }` storing ASCII-lowercased keys/prefix, configured via:
  - `.with_keys<I, S>(keys: I)` (mirrors `EnvSource::with_keys` naming and semantics)
  - `.with_key_prefix(prefix: impl Into<String>)`
  Filtering runs *after* fetching pages and *before* `resolve_references(&mut items)` and `to_flat(items)`.
- **Rationale**: Azure App Configuration's server-side `?key=` query filter is case-sensitive, so `key=NSE:*` drops lowercase keys like `nse:schemas:dump`. Filtering locally after paging matches case-insensitively and still prevents unrelated Key Vault references from failing or being over-fetched, and prevents unrelated keys from causing `Error::MergeConflict` during `dot_keys_to_json`.
- **Alternatives considered**: Passing `?key=<prefix>*` to Azure was rejected because it breaks case-insensitive matching against stores containing mixed-case keys.

### 2. Optional blank-value omission (`ignore_blank_values`)
- **Decision**: Add `ignore_blank_values: bool` (default `false`) toggled via `.ignore_blank_values()`. When enabled, `to_flat` skips any item whose value satisfies `value.trim().is_empty()`.
- **Rationale**: Preserves 100% backwards compatibility for callers relying on empty strings while letting layered setups (such as App Configuration above Key Vault) prevent blank placeholders from shadowing lower-priority secrets.

### 3. Same-origin `@nextLink`, cycle detection, page cap, and HTTPS Key Vault URIs
- **Decision**:
  - Parse `self.endpoint` into `reqwest::Url` at the start of `load()`, rejecting non-`http`/`https` schemes or invalid URLs cleanly with `Error::Other`.
  - Resolve each `@nextLink` relative to the parsed endpoint via `endpoint.join(&link)` and verify `resolved.origin() == endpoint.origin()`.
  - Track `visited: HashSet<String>` (including the first page URL) and enforce `pages <= self.max_pages` (default `100`, configurable via `.with_max_pages(usize)` with a minimum of `1`).
  - Match Key Vault reference `content_type` by splitting at `;` (stripping media-type parameters), trimming whitespace, and comparing with `eq_ignore_ascii_case("application/vnd.microsoft.appconfig.keyvaultref+json")`.
  - Validate `reference.uri` in `resolve_secret` with `reqwest::Url::parse` and require `scheme() == "https"` and a non-empty host before attaching `.bearer_auth(token)` (with a `#[cfg(test)]` escape hatch only for local loopback mock HTTP tests of the happy path, keeping non-test builds strictly `https`-only).
- **Rationale**: Prevents bearer-token exfiltration to attacker-controlled or misconfigured redirect/reference hosts and bounds memory/latency on malformed stores. Uses `reqwest::Url` directly so `Cargo.toml` needs no new dependencies.

### 4. Default HTTP timeout and bounded transient retries
- **Decision**:
  - Build the default `reqwest::Client` in `AzureAppConfigSource::new` with `.timeout(Duration::from_secs(10))` (falling back safely via `unwrap_or_else(|_| reqwest::Client::new())` to avoid panicking inside an infallible constructor; `.with_client(...)` continues to override it).
  - Retry transient failures (`reqwest` transport/timeout errors and HTTP `408`, `429`, `500..=599`) up to `max_retries` times (default `3`, configurable via `.with_max_retries(u32)`), waiting `800 ms * 2^attempt` (`0.8 s`, `1.6 s`, `3.2 s`) via `azure_core::sleep::sleep` (already in `azure_core` 1.1; zero new crates). Tests inject a zero-delay retry backoff helper (`#[cfg(test)]`) so retry tests execute in milliseconds.
  - Apply the same bounded transient retry helper to both App Configuration page fetches and Key Vault reference secret fetches, while failing immediately on non-retryable `4xx` responses (e.g., `401`, `403`, `404`).
- **Rationale**: Prevents hung TCP connections from stalling callers indefinitely and smooths brief Azure control/data-plane blips without masking auth or RBAC errors.

### 5. Deterministic last-listed-wins for multi-label keys
- **Decision**: Keep `to_flat` iterating `items` in Azure listing order into a `HashMap<String, String>` so when no single `.with_label(...)` is set, later items overwrite earlier items deterministically.

## Risks / Trade-offs

- **[Risk] Default 10 s timeout + 3 retries could take up to ~45 s on a fully blackholed endpoint** → Callers that need stricter bounds can pass `.with_client(...)` with a shorter timeout and/or `.with_max_retries(0..=N)`, or wrap `load()` in `tokio::time::timeout`.
- **[Risk] `max_pages = 100` might cap an unusually large store (>10,000 unfiltered keys)** → `.with_max_pages(n)` allows callers with huge stores to raise the limit explicitly.
- **[Risk] Local key filtering fetches full store pages even when `.with_keys()` selects 10 keys** → Necessary because Azure App Configuration's `?key=` filter is case-sensitive; typical NSE-scale stores are 1–2 pages, so network overhead is negligible.

## Migration Plan

1. Implement and verify changes on branch `feat/azure-app-config-hardening` in `/datapool/projects/stratify`.
2. Run full CI matrix (`cargo fmt --check`, `clippy` across default/`logging`/`all-features` + examples, `cargo test` across all feature sets, default-tree leak check, `cargo doc`, `cargo-deny`), `qualia`, and independent adversarial review.
3. Bump `Cargo.toml` to `1.2.0`, update `CHANGELOG.md`, open/merge PR and publish `stratify 1.2.0` to crates.io (with user confirmation).
4. Consume `stratify = "1.2"` in `Network-State-Engine` PR #1225.
