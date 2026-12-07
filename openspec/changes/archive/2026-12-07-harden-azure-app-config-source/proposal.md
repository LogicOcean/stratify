# Proposal

## Why

Production services sharing an Azure App Configuration store need `AzureAppConfigSource` to scope reads safely to their own keys, guard against SSRF/token leakage and unbounded pagination on `@nextLink` and Key Vault references, apply default timeouts and bounded retries on transient Azure outages, and optionally skip blank placeholders that would shadow lower-priority sources such as Key Vault. Today `stratify` 1.1.0 lacks these safeguards, forcing downstream services (such as NSE's Rust API) to hand-roll custom App Configuration clients.

## What Changes

- Add case-insensitive local key filtering builders to `AzureAppConfigSource` — `.with_keys(...)` (mirroring `EnvSource::with_keys`) and `.with_key_prefix(...)` — applied *before* Key Vault reference handling and `dot_keys_to_json` nesting so unrelated keys and unrelated Key Vault references in a shared store are ignored.
- Add `.ignore_blank_values()` (off by default for backwards compatibility) so empty or whitespace-only App Configuration values are omitted instead of shadowing lower-priority sources.
- Enforce same-origin `@nextLink` validation against the configured store endpoint, visited-URL cycle detection, and a configurable page cap (default `100`, overridable via `.with_max_pages(...)`) so bearer tokens are never sent to foreign origins and pagination cannot loop forever.
- Enforce `https://` scheme validation on Key Vault reference URIs before sending Entra ID bearer tokens, and match the Key Vault reference content type case-insensitively per RFC 9110 (`application/vnd.microsoft.appconfig.keyvaultref+json`, ignoring `;...` parameters).
- Configure a bounded default HTTP timeout (`10 s`) on the default `reqwest::Client` (still overridable via `.with_client(...)`) and bounded transient retry with exponential backoff (`3` retries on transport failures, `408`, `429`, and `5xx`, configurable via `.with_max_retries(...)`, honoring `Retry-After` if sensible or capped exponential delay).
- Validate the configured endpoint URL (`http://` or `https://`) during `load()` without changing the infallible `AzureAppConfigSource::new` signature (preserving 1.x SemVer compatibility).
- Add comprehensive offline unit and loopback HTTP tests (`tokio::net::TcpListener` / wire-level mock HTTP responses) covering filtering, pagination, security rejections, retries, blank-value handling, and Key Vault reference validation.
- Update `CHANGELOG.md`, rustdoc, and bump crate version to `1.2.0`.

## Capabilities

### New Capabilities
- `azure-app-config-source`: Production-hardened Azure App Configuration source supporting Entra ID authentication, local case-insensitive key filtering, blank-value omission, same-origin bounded pagination, RFC-compliant Key Vault reference handling, and bounded transient retries.

### Modified Capabilities
<!-- None — this repository is newly initialized with OpenSpec. -->

## Impact

- **Affected code**: `src/config/source/azure_source.rs`, `Cargo.toml` (version `1.2.0`; no new external crates — uses `reqwest::Url` and `azure_core::sleep` already in the `azure` feature tree), `CHANGELOG.md`.
- **APIs**: Strictly additive builder methods on `AzureAppConfigSource`; zero breaking changes to any existing `1.x` public signature.
- **Dependencies**: Zero changes to the default (config-only) or `logging` dependency trees; `azure` feature remains crypto-free (Entra ID `TokenCredential` only).
- **Downstream consumers**: Enables `Network-State-Engine` (`packages/api`, PR #1225) and future services to adopt `stratify = { version = "1.2", features = ["azure", ...] }` directly without maintaining a custom App Configuration HTTP client.
