# azure-app-config-source Specification

## Purpose

Defines the observable configuration-loading, filtering, security, and resilience guarantees of `AzureAppConfigSource` when reading key-values and optional Key Vault references from Azure App Configuration using Entra ID authentication.

## Requirements

### Requirement: Case-insensitive local key filtering
The system SHALL allow callers to restrict loaded Azure App Configuration entries by an explicit allowlist of keys or by a key prefix, matched ASCII case-insensitively locally before Key Vault reference processing or hierarchical nesting.

#### Scenario: Allowlist ignores unrelated keys and unrelated Key Vault references
- **WHEN** a caller configures an explicit key allowlist containing `NSE:Snowflake:account` and the store returns `nse:snowflake:account`, an unrelated Key Vault reference `Other:Secret`, and unrelated conflicting keys `Misc` and `Misc:Sub`
- **THEN** only `nse:snowflake:account` is retained, no Key Vault reference error or Key Vault fetch occurs for `Other:Secret`, and no merge conflict occurs for `Misc`

#### Scenario: Prefix filter retains matching keys regardless of case
- **WHEN** a caller configures a key prefix `NSE:` and the store returns `nse:schemas:dump` and `Other:Key`
- **THEN** `nse:schemas:dump` is included in the loaded configuration and `Other:Key` is excluded

#### Scenario: Unfiltered source preserves existing full-store loading
- **WHEN** a caller does not configure a key allowlist or key prefix
- **THEN** every key-value returned by the store is processed according to existing behavior

### Requirement: Optional omission of blank values
The system SHALL allow callers to opt in to omitting key-values whose string value is empty or whitespace-only so blank App Configuration entries do not shadow lower-priority configuration sources.

#### Scenario: Blank values omitted when enabled
- **WHEN** blank-value omission is enabled and the store returns `NSE:Snowflake:user` with value `"   "` alongside `NSE:Snowflake:account` with value `"acct"`
- **THEN** `nse.snowflake.user` is omitted from the source output and `nse.snowflake.account` is present

#### Scenario: Blank values preserved by default
- **WHEN** blank-value omission is not enabled and the store returns `App:Blank` with value `""`
- **THEN** `app.blank` is emitted as `""`, preserving backwards compatibility

### Requirement: Same-origin bounded pagination
The system SHALL enforce same-origin validation, cycle detection, and a configurable maximum page count when following `@nextLink` pagination links from Azure App Configuration.

#### Scenario: Relative or same-origin next link succeeds
- **WHEN** page 1 returns a relative `@nextLink` or an absolute `@nextLink` matching the configured store origin
- **THEN** the system fetches the next page with the Entra ID bearer token and combines items from both pages

#### Scenario: Cross-origin next link is rejected before sending credentials
- **WHEN** a page returns an absolute `@nextLink` pointing to a different scheme, host, or port than the configured store endpoint
- **THEN** the system returns an error without issuing an HTTP request to the foreign origin

#### Scenario: Repeated next link aborts pagination
- **WHEN** a page returns a `@nextLink` that resolves to a URL already visited during the current load
- **THEN** the system returns an error rather than looping

#### Scenario: Exceeding page limit aborts pagination
- **WHEN** a store continues returning distinct `@nextLink` values beyond the configured page limit
- **THEN** the system returns an error once the page limit is exceeded

### Requirement: Safe Key Vault reference detection and URI validation
The system SHALL detect Key Vault references using RFC 9110 case-insensitive media-type matching and SHALL reject non-HTTPS, unrecognized non-Azure Key Vault hosts, non-`/secrets/` paths, or credential-bearing Key Vault reference URIs before sending Entra ID bearer tokens, without leaking embedded credentials in error messages.

#### Scenario: Mixed-case content type is recognized as a Key Vault reference
- **WHEN** a retained item has content type `Application/Vnd.Microsoft.AppConfig.KeyVaultRef+JSON; charset=utf-8`
- **THEN** the system treats the item as a Key Vault reference

#### Scenario: Non-HTTPS or unrecognized Key Vault reference URI is rejected
- **WHEN** Key Vault reference resolution is enabled and a retained reference envelope specifies an `http://`, arbitrary non-Azure host, non-`/secrets/` path, credential-bearing, or malformed URI
- **THEN** the system returns an error naming the key without sending a bearer token to that URI and without echoing embedded credentials

### Requirement: Bounded request timeouts and transient retries
The system SHALL apply a finite default HTTP timeout and bounded transient retry with exponential backoff for transport failures and retryable HTTP statuses (`408`, `429`, `5xx`), while failing immediately on non-retryable `4xx` responses.

#### Scenario: Transient server error recovers on retry
- **WHEN** Azure App Configuration returns HTTP `503` on the first attempt and HTTP `200` with valid JSON on the second attempt
- **THEN** the system retries and returns the loaded configuration

#### Scenario: Non-retryable client error fails without retrying
- **WHEN** Azure App Configuration returns HTTP `403`
- **THEN** the system fails immediately without issuing retry attempts

#### Scenario: Endpoint URL is validated on load
- **WHEN** the source is constructed with a malformed or non-HTTP(S) endpoint URL and `load()` is called
- **THEN** the system returns a configuration error without panicking
