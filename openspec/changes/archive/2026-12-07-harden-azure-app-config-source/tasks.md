# Tasks

## 1. Local Key Filtering and Blank-Value Handling

- [x] 1.1 Add case-insensitive `.with_keys(...)` and `.with_key_prefix(...)` filters to `AzureAppConfigSource` in `src/config/source/azure_source.rs`, applied before `resolve_references` and `to_flat`, with unit and loopback HTTP tests proving unrelated keys, unrelated Key Vault references, and unrelated shape-colliding keys are ignored (`cargo test --features azure`).
- [x] 1.2 Add `.ignore_blank_values()` to `AzureAppConfigSource` (default `false`) and add tests verifying blank/whitespace values are omitted when enabled and preserved by default (`cargo test --features azure`).

## 2. Pagination, Origin, and Key Vault Reference Hardening

- [x] 2.1 Validate `endpoint` as an `http`/`https` URL on `load()`, enforce same-origin `@nextLink` resolution via `reqwest::Url::join`, add visited-URL cycle detection, and enforce a configurable page cap (`.with_max_pages`, default `100`), with loopback HTTP tests covering relative/same-origin paging, cross-origin rejection without sending tokens, repeat-URL rejection, and max-pages overflow (`cargo test --features azure`).
- [x] 2.2 Switch `is_key_vault_ref` to RFC 9110 case-insensitive media-type matching and validate Key Vault `reference.uri` as `https://` with a host before sending bearer tokens, with unit and HTTP tests covering mixed-case content types and non-HTTPS/malformed URI rejection (`cargo test --features azure`).

## 3. Default Timeout and Bounded Transient Retries

- [x] 3.1 Configure a `10 s` default request timeout on the built-in `reqwest::Client` (retaining `.with_client(...)` override) and add bounded transient retries (`3` retries by default, configurable via `.with_max_retries(...)`) with exponential backoff via `azure_core::sleep::sleep` for transport errors and `408`/`429`/`5xx`, with loopback HTTP tests proving retry recovery on `503`/`429`, immediate failure on `403`, and exhaustion reporting (`cargo test --features azure`).

## 4. Release Metadata, Quality Gate, and Adversarial Review

- [x] 4.1 Update rustdoc on `AzureAppConfigSource`, bump `Cargo.toml` to `1.2.0`, and document the release in `CHANGELOG.md`; verify `cargo doc --no-deps --all-features` passes with `RUSTDOCFLAGS="-D warnings"`.
- [x] 4.2 Run the full `stratify` CI matrix locally (`cargo fmt --all -- --check`, `cargo clippy --all-targets` across default/`logging`/`all-features` + examples, `cargo test` across default/`logging`/`all-features`, default-tree logging leak check, `cargo-deny check advisories bans sources licenses`, and runnable examples) and confirm all pass.
- [x] 4.3 Run `qualia --allow-skipped --no-cache /datapool/projects/stratify` and verify zero security/reliability/style regressions (score >= 90).
- [x] 4.4 Run an independent adversarial code review against the `stratify` diff, fix any blocking findings with regression tests, and re-verify `openspec validate --all --strict`, `cargo test --all-features`, and `qualia`.

## Workflow follow-up

- Commit, push, and publish `stratify` `1.2.0` to crates.io (with user confirmation), then archive this OpenSpec change.
