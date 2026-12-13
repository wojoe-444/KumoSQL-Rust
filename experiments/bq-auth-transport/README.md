# BigQuery authentication and HTTPS: what to delegate (issue #317)

A dependency study of `kumosql-bq`'s [`auth.rs`](../../crates/kumosql-bq/src/auth.rs) and
[`transport.rs`](../../crates/kumosql-bq/src/transport.rs), with an offline prototype of the boundary
KumoSQL would keep under any maintained library. Nothing here changes a shipped crate, adds a
production dependency, or changes behaviour. The folder is its own Cargo workspace and is not built,
tested or released with the root workspace.

## Recommendation

**Retain** KumoSQL's credential code and its request policy. **Reuse selectively**: keep delegating
HTTP to a maintained client (reqwest, already the case) and treat a maintained auth library only as
an optional, caller-constructed `TokenProvider`, never as the default or as the discovery mechanism.
**Do not migrate** to a BigQuery SDK.

Why, in one line each (evidence below):

1. The parts that matter for the caller's bill and data (read-only checks, dry run first, byte cap,
   `maximumBytesBilled`, job label, row cap, explicit billing project, no retry of `jobs.query`) are
   KumoSQL-specific. No candidate library enforces them, and two of them work against them: the
   official SDK reissues failed query jobs, and `gcp_auth` retries every token failure.
2. Every maintained auth library and the official SDK need a C toolchain with their default
   features (`aws-lc-sys` or `ring`). On this Windows GNU host without `gcc` none of them built, while
   the current pure-Rust signer plus reqwest/native-tls did. Without default features
   `google-cloud-auth` compiles, but only does TLS or signing once the caller installs a rustls
   crypto provider, which today means `ring` or `aws-lc-rs` again. The workspace states "no C build
   dependencies anywhere".
3. The official crates (`google-cloud-auth` 1.19.0, `google-cloud-bigquery` 0.20.0) declare
   `rust-version = 1.91.0`; the workspace MSRV is 1.90. They are async-only, run a background tokio
   refresh task, and create their own HTTP client, so their token traffic bypasses the injectable
   `BqTransport` and its tests.
4. The libraries' default discovery reaches further than KumoSQL's: the GCE metadata server over
   plain `http://metadata.google.internal`, and (gcp_auth) the gcloud CLI even when a credentials
   file exists but fails.
5. The current code is small, fully offline-tested through `MockTransport`, and already pluggable:
   `TokenProvider`, `JwtSigner`, `CommandRunner`, `EnvSource`, `Clock` and `BqTransport` are traits.

Follow-ups this study supports (each a separate, reviewable change; none is made here):

| # | Change | Kind | Why |
|---|---|---|---|
| F1 | Restrict a credentials file's `token_uri` to Google's token endpoints (or a caller-supplied allowlist) | policy hardening | Today any `https` host is accepted, so a crafted `GOOGLE_APPLICATION_CREDENTIALS_JSON` can send the refresh token or signed assertion elsewhere. The prototype's `Destinations` shows the rule. |
| F2 | Upgrade `rsa` 0.9.10 to 0.10 | selective reuse | [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071) (Marvin timing side channel) lists `>= 0.10.0` as patched; 0.10.0 declares MSRV 1.87 and stays pure Rust. Local signing makes remote timing hard to observe, but the advisory applies to the locked version. |
| F3 | Put a timeout on the `gcloud auth print-access-token` subprocess | robustness | `SystemCommandRunner` waits without limit; stdin is null so prompts fail, but a hung `gcloud` blocks the caller. |
| F4 | If retries are added, adopt the prototype's rule: retry only metadata `GET`s, `getQueryResults`, dry runs and token exchanges; never `jobs.query` or a non-dry-run `jobs.insert` | policy | BigQuery says `requestId` gives no idempotency for read-only queries; a retried query after a timeout can start a second billed job (see the control test). |
| F5 | When reqwest 0.12 stops receiving fixes, move to reqwest 0.13 with `default-features = false, features = ["native-tls", ...]`, or spike ureq 3 with `native-tls` | transport reuse | 0.13's default TLS is rustls + aws-lc (C toolchain). ureq 3 + native-tls adds 16 crates over the offline graph versus 55 for the current reqwest, and alone compiled 24 units into 52 MB versus 96 units and 220 MB for reqwest 0.13 + native-tls; kumosql-bq is blocking-only. |
| F6 | Optional `google-cloud-auth` adapter crate implementing `TokenProvider`, for workload identity federation, impersonation or the metadata server | optional reuse | Only when a caller asks; built from caller-chosen credential JSON (`user_account::Builder`, `service_account::Builder`, ...), never `credentials::Builder::default()`; outside the default feature set; documents that its traffic does not use `BqTransport`. Blocked today by MSRV 1.91. |

Rollback for each: they are independent. F1–F4 are local code changes covered by existing and
prototype tests and revert as single commits. F5 keeps the `BqTransport` trait, so the old
`ReqwestTransport` can be restored behind the same feature name. F6 lives in its own crate; removing
it changes nothing for other callers.

Tests any of these must keep or add: everything under "What the prototype shows" below; the existing
`kumosql-bq` offline suite; the CI checks that `kumosql-cli` and the Python bindings do not depend on
reqwest; `node measure.mjs check-consumer` (default `kumosql` free of HTTPS crates on Linux, Windows
and macOS targets, with the `bigquery` feature as a control); an MSRV 1.90 build; and a build on a
host without a C compiler (the windows-gnu CI job) for anything in the `bigquery` feature.

## Pins and reproduction

* Revision: `origin/main` at `3dffe98` (2026-12-12). Toolchain: rustc/cargo 1.100.1,
  host `x86_64-pc-windows-gnu`, 16 logical CPUs, shared and busy (about 80% load from other work).
* Upstream facts come from crates.io package metadata (`/api/v1/crates/<name>`, read 2026-12-12) and
  from the published sources of the exact versions below, as Cargo unpacks them. File references
  such as `gcp_auth-0.13.1/src/types.rs` are paths inside those packages.
* `probes/<name>/` are minimal crates with one dependency each and a committed `Cargo.lock`. Probes
  that depend on KumoSQL started from the workspace lock so versions match it.

```sh
cd experiments/bq-auth-transport
node measure.mjs graph            # dependency graphs for 4 targets -> report/graph.json (no compiling)
node measure.mjs check-consumer   # default kumosql has no HTTPS crates; exit 1 otherwise
BQ_STUDY_REPEATS=3 node measure.mjs build [probe...]   # clean builds -> report/builds.json
cargo test --locked                               # prototype, offline
cargo test --locked --features real-transport     # adds 127.0.0.1 timeout tests over ReqwestTransport
```

`build` uses `-j2`, no debug info, no incremental state and a fresh target folder per run under the
OS temp folder (or `$BQ_STUDY_TARGET_ROOT`), deletes it afterwards, and refuses to start while less
than `$BQ_STUDY_MIN_FREE_GB + 2` GB (default 10) is free.

Local side effects: Cargo downloads the probes' crates into its usual cache (`~/.cargo/registry`) the
first time; the scripts write only `report/*.json`; build targets are deleted. No credential is read
(tests use `MapEnv` with an empty temp folder as `CLOUDSDK_CONFIG`, `APPDATA`, `HOME` and
`USERPROFILE`, and `without_gcloud()`), no process is started, and nothing is sent to Google. The
only network use is Cargo fetching crates from crates.io.

## Inventory of the current code

| Area | Current behaviour | Where |
|---|---|---|
| Credential sources | In order: explicit token; `BQ_ACCESS_TOKEN` (read on every call); `GOOGLE_APPLICATION_CREDENTIALS_JSON`; `GOOGLE_APPLICATION_CREDENTIALS` (a missing file is an error, not a fallback); the ADC file (`$CLOUDSDK_CONFIG`, else `%APPDATA%\gcloud`, else `~/.config/gcloud`); `gcloud auth print-access-token --quiet` only when no credentials file exists. File types: `authorized_user` and `service_account`; others (`external_account`, `impersonated_service_account`, ...) are refused with a message. The metadata server is never used. | `auth.rs` `locate`, `token_from_credentials` |
| Service accounts | JWT (`iss`, `scope`, `aud`, `iat`, `exp = iat + 3600`, optional `kid`) signed RS256 by the pure-Rust `RsaJwtSigner` (PKCS#8/PKCS#1, at least 2048 bits). Replaceable (`with_signer`) or refusable (`without_signer`). | `auth.rs`, `rs256.rs` |
| Scope | `bigquery.readonly` by default (`with_scope` can change it). | `BIGQUERY_READONLY_SCOPE` |
| Token lifetime and refresh | Cached at most 1800 s, and until 60 s before Google's `expires_in`. Dropped when the credential material changes. One refresh at a time (the cache lock is held while fetching). Fixed tokens are never cached. No proactive or background refresh. | `Authenticator::token` |
| Destinations | `https://bigquery.googleapis.com/bigquery/v2/...` (path segments percent-encoded); `https://oauth2.googleapis.com/token`, or the credentials file's `token_uri` when it is any `https` URL with a host (see F1). | `transport.rs` constants, `dryrun.rs` `project_base`, `auth.rs` `token_uri` |
| Timeouts | 60 s per HTTP request (`ReqwestTransport::new`; `with_timeout`/`with_client` override). Bounded query: `jobs.query` and each poll ask BigQuery to wait `timeoutMs = 30000`; the client stops polling once `BoundedQueryOptions::timeout` (default 120 s) has passed, checked before each poll, so the worst case is about 30 + 120 + 30 s. Schema lookup: 60 s per analysis. `gcloud`: none (F3). | `transport.rs`, `dryrun.rs`, `schema_fetch.rs` |
| Retries | None on the network. Schema lookup stops asking for 60 s after credentials fail and for 1 h about denied tables; the access cache probes at most 3 tables. `state.json` reads retry briefly (local file). | `schema_fetch.rs`, `access_cache.rs`, `settings.rs` |
| TLS and proxies | reqwest 0.12.28 `default-tls` = native-tls: SChannel (Windows), Security.framework (macOS), OpenSSL via `openssl-sys` (Linux: needs OpenSSL headers to build, libssl to run). OS root store. `http2`, `charset`, `json`, `blocking`. With `default-features = false` reqwest still honours `ALL_PROXY`, `HTTP(S)_PROXY` and `NO_PROXY` from the environment (`hyper-util-0.1.21/src/client/proxy/matcher.rs`, `Builder::from_system` without `client-proxy-system`); OS proxy settings are not read. `with_client` lets callers set proxies, roots or `no_proxy`. | `Cargo.toml`, `transport.rs` |
| Error redaction | `SecretString` hides values in `Debug`; `AuthError` never carries a token, refresh token or key, only the OAuth `error` code; a signer's message is shown only if it cannot be key material; transport errors drop the URL (`without_url`); non-JSON error bodies are clipped to 1000 characters and can surface as BigQuery's message; `BqError` texts never include SQL. `ExecutionContext` hashes project, location and principal, never secrets. | `auth.rs`, `transport.rs`, `error.rs` |
| Injectable seams | `BqTransport` (`MockTransport` records every request), `TokenProvider` (any type; `&str` works), `EnvSource`/`MapEnv`, `CommandRunner`/`NoCommands`, `JwtSigner`, `Clock`/`ManualClock`, in-memory `StateStore`. | all of `kumosql-bq` |

KumoSQL-specific policy that a library would not provide and must stay in KumoSQL:

* one read-only `SELECT` checked locally (single statement, `SELECT`/`WITH`/`(` start, no writing
  keywords, at most 20,000 characters) — `sql_validation.rs`;
* a free dry run before any query, refusal unless BigQuery says `statementType = SELECT`, and
  refusal when the estimate exceeds the byte cap — `dryrun.rs` `run_bounded_query`;
* `maximumBytesBilled` on the job, the `kumosql=<label>` job label, a row cap that errors instead of
  truncating, `BqError::is_byte_cap` so over-cap queries are not retried in another form;
* byte-cap bounds in Settings (10 MB minimum, 1 GiB default, 1 TiB maximum) — `settings.rs`;
* an explicit billing project (`BillingProjectRequired`), with free dry runs for access and cost
  checks run in that project only — `access_cache.rs` `check_access_and_cost`;
* opt-in schema lookup with table, wildcard, worker and time limits — `schema_fetch.rs`;
* cache namespaces per project, location and principal — `auth.rs` `ExecutionContext`;
* the HTTPS transport only behind the `bigquery`/`reqwest-transport` features, checked in CI for the
  CLI and the Python bindings, and requests only on explicit calls (`kumosql-mcp` `Warehouse`).

## Options compared

Versions are the newest stable releases on crates.io on 2026-12-12. "Graph" is the number of crates
compiled for `x86_64-pc-windows-gnu` (normal and build edges, `cargo tree`), "added" is how many of
those are not already in the offline `kumosql-bq` graph (94 crates). "Highest MSRV" is the largest
`rust-version` declared anywhere in the graph. Full data per target, duplicates and licences:
`report/graph.json`.

| Option (version, published) | Licence | Highest MSRV | Graph / added | C toolchain (default features) | Model | Default discovery and network behaviour | Retries and timeouts |
|---|---|---|---|---|---|---|---|
| **Current**: kumosql-bq + reqwest 0.12.28 (2025-12-22), native-tls | MIT OR Apache-2.0 | 1.90 (kumosql-bq) | 149 / 55 | none on Windows/macOS; OpenSSL on Linux | blocking | fixed order above; no metadata server; gcloud only without a file; env proxies | none; 60 s per request |
| reqwest 0.13.5 (2026-09-08), defaults | MIT OR Apache-2.0 | 1.88 | 112 / 70 | `aws-lc-sys` (+`cmake` in graph) | async + `blocking` | `system-proxy` on by default (env plus OS settings) | no retries; `blocking` client defaults to a 30 s timeout (`src/blocking/client.rs`), async has none |
| reqwest 0.13.5, `native-tls` | MIT OR Apache-2.0 | 1.88 | 95 / 54 | none; OpenSSL on Linux | async + `blocking` | env proxies | as above |
| ureq 3.6.0 (2026-12-05), defaults | MIT OR Apache-2.0 | 1.85 | 38 / 30 | `aws-lc-sys` | blocking, no tokio | rustls with bundled webpki roots | no request retries (only interrupted reads); timeouts configurable |
| ureq 3.6.0, `native-tls` | MIT OR Apache-2.0 | 1.85 | 23 / 16 | none; OpenSSL on Linux | blocking, no tokio | OS roots | as above |
| gcp_auth 0.13.1 (2026-12-07, djc) | MIT | 1.88 | 105 / 60 (`ring` variant 100 / 54) | `aws-lc-sys` (or `ring`) | async (tokio, hyper) | `provider()`: `GOOGLE_APPLICATION_CREDENTIALS`, ADC file, then **metadata server over `http://metadata.google.internal`**, then **gcloud CLI** (`src/lib.rs`, `metadata_service_account.rs`) | every token failure retried, 5 attempts, 50–400 ms backoff, failure bodies logged at `warn` via `tracing` (`src/types.rs`); no request timeout; HTTP client not injectable (`pub(crate)`) |
| google-cloud-auth 1.19.0 (2026-11-11, googleapis) | Apache-2.0 | **1.91.0** | 141 / 96 (no-default: 133 / 88, but a rustls crypto provider must then be supplied) | `aws-lc-sys` | async; background `tokio::spawn` refresh 240 s before expiry (`src/token_cache.rs`) | `credentials::Builder::default()` = ADC: `GOOGLE_APPLICATION_CREDENTIALS`, well-known file, else **metadata server** (`src/credentials.rs` `load_adc`, `src/mds/client.rs`; `GCE_METADATA_HOST` overrides). Explicit builders per credential type exist, with `with_token_uri`. Supports external account, impersonation, MDS, GDCH, API keys. | configurable retry, backoff and throttling per builder; creates its own `reqwest::Client` (`user_account.rs`), not injectable |
| yup-oauth2 12.1.2 (2026-01-07) | MIT OR Apache-2.0 | 1.88 | 104 / 58 | `ring` | async (hyper) | service account, ADC, installed flow (can persist tokens to a file) | — |
| google-cloud-bigquery 0.20.0 (2026-11-11, googleapis) | Apache-2.0 | **1.91.0** | 232 / 172 | `aws-lc-sys` | async; Arrow | ADC via google-cloud-auth; reads `GOOGLE_CLOUD_RUST_BIGQUERY_REST_THRESHOLD` (`query/storage_reader.rs`); Storage Read API off by default and behind an unstable cfg | RPCs retried up to 6 attempts, delays to 32 s; failed query jobs **reissued with a fresh `request_id`**, 3 attempts (`query/retry_policy.rs`, `query/builder.rs`); `jobCreationMode = JOB_CREATION_OPTIONAL` by default. Still 0.x ("1.0 in the following release", `src/lib.rs`). The crate name was published by another author up to 0.15 (2025-02) before Google's 0.16. |
| gcp-bigquery-client 0.28.0 (2026-02-01, community) | MIT OR Apache-2.0 | 1.88 | 170 / 120 | `ring` | async; reqwest 0.12 + yup-oauth2 | service account file, ADC, installed flow | REST models expose `dryRun`, `maximumBytesBilled`, `requestId`; no client retry found |
| google-bigquery2 7.0.0+20251130 (2026-01-01, generated) | MIT | 1.88 | 117 / 69 | `ring` | async; yup-oauth2 | as yup-oauth2 | 1,263 downloads in 90 days: little use |

All licences in every graph are permissive (MIT, Apache-2.0, BSD, ISC, Zlib, Unicode-3.0,
CDLA-Permissive-2.0, MPL-2.0 already in the offline graph); none is copyleft beyond MPL-2.0.

Platform coverage, from the per-target graphs: the current transport needs OpenSSL only on Linux;
every rustls-based default needs a C compiler on all three targets (`aws-lc-sys` also pulls `cmake`
into the graph); `ring`-based ones need a C compiler everywhere.

The default `kumosql` consumer (an independent Cargo project depending on `crates/kumosql` with
default features) compiles 145 crates on Windows and contains none of `reqwest`, `hyper`, `h2`,
`rustls`, `native-tls`, `openssl` or `ureq` on Linux, Windows or macOS targets; with `bigquery` it
gains reqwest and 44 more crates (`node measure.mjs check-consumer`).

## Measured build cost

`report/builds.json`: clean `cargo build --lib -j2` per probe, no debug info, no incremental state,
crates already downloaded. Probes that built were run twice; the table shows both times. The
machine was shared and heavily loaded, so the same probe varied by up to 75% (the offline graph
took 186 s and 323 s): compare compiled units and target size first, and read seconds as rough
ordering only.

| Probe | Result | Wall time (2 runs) | Units compiled | Target size |
|---|---|---|---|---|
| bq-offline (kumosql-bq, no transport) | built | 186 s, 323 s | 95 | 238 MB |
| bq-reqwest-current (`reqwest-transport`, reqwest 0.12.28 native-tls) | built | 152 s, 180 s | 150 | 380 MB |
| reqwest 0.13.5 `native-tls` alone | built | 59 s, 66 s | 96 | 220 MB |
| ureq 3.6.0 `native-tls` alone | built | 19 s, 29 s | 24 | 52 MB |
| google-cloud-auth 1.19.0, no default features | built (no crypto provider: unusable until the caller installs one, which today means `ring` or `aws-lc-rs`) | 122 s, 130 s | 134 | 387 MB |
| google-cloud-auth 1.19.0 default | **failed**: `aws-lc-sys` 0.48.0 needs `gcc` | 39 s to failure | 41 | — |
| gcp_auth 0.13.1 default | **failed**: `aws-lc-sys` | 50 s | 27 | — |
| gcp_auth 0.13.1 `ring` | **failed**: `ring` 0.17.14 needs `gcc` | 54 s | 32 | — |
| google-bigquery2 7.0.0 | **failed**: `ring` | 52 s | 35 | — |
| gcp-bigquery-client 0.28.0 | **failed**: `ring` | 154 s | 55 | — |

Not built: `google-cloud-bigquery`, `reqwest-013-default`, `ureq-3-default` and `yup-oauth2`. Their
graphs contain `aws-lc-sys` or `ring`, which failed the same way in every probe above. Measuring
the C-based stacks needs a host with a C compiler: `BQ_STUDY_REPEATS=3 node measure.mjs build <probe>`.

The standalone probes (reqwest 0.13, ureq, google-cloud-auth) do not include kumosql-bq, so add the
offline graph's cost when comparing them with `bq-reqwest-current`; the "added" column of the
options table gives the crate-count difference. The prototype's own test build took 3 m 16 s, and
adding `real-transport` about 2 m more, on the same host.

## The prototype

`src/guard.rs` — `GuardedTransport<T: BqTransport>`, a decorator any transport (reqwest, ureq, a
library-backed one) can sit under:

* `Destinations`: only the BigQuery API base and exact token endpoints, `https` only, compared by
  scheme, host, port, path prefix and no user-info. Refusals use a fixed message without the URL.
* `RequestKind`: metadata `GET`, `getQueryResults`, `jobs.insert` dry run, token exchange — or
  `Billable` (`jobs.query`, real `jobs.insert`, anything else posted to the API, including a
  `dryRun` flag on `jobs.query`, which is not trusted).
* `RetryPolicy`: bounded attempts with capped doubling delays, on 408/429/5xx or no answer, for
  retry-safe kinds only. Billable requests are sent exactly once.
* Connection errors carry a fixed message. A lower layer can include SQL or credentials in
  arbitrary formats, so the wrapper discards the original text. HTTP responses still go to the
  caller for decoding.

`src/library_token.rs` — `LibraryTokenProvider<C: ExternalCredentials>`, the shape an adapter over
a maintained auth library would take: a caller-constructed credential (no discovery entry point)
turned into a `kumosql_bq::TokenProvider` that caches to the same 1800 s / 60 s-margin rule, serves
a still-valid token when a refresh fails, fails fast for 30 s after a failure instead of calling
the library on every request, and shows only the failure class, never the library's text.

### What the prototype shows (all offline)

`tests/boundary.rs` (MockTransport and fake credentials):

* `jobs.query` answered 503, or its connection dropped, is sent once; a blanket retry layer (the
  negative control) sends it three times.
* Dry runs retry within the limit (waits 100 ms, 200 ms) and the query still runs once; retries stop
  at the limit; 403 is not retried.
* Over-cap, non-`SELECT`, multi-statement, writing and project-less queries are still refused before
  any billable request, and the billing project, `maximumBytesBilled`, label and location reach the
  wire unchanged.
* A credentials file whose `token_uri` points elsewhere never receives the refresh token (zero
  requests); no credentials means no request and no process; a failing token endpoint is called a
  bounded number of times and its echoed secrets do not appear in the error.
* Library tokens: cached to the cap, refreshed 60 s early, stale-but-valid served on failure,
  cool-down after failure, no library text in `Display` or `Debug`, and a failing credential stops
  the operation before any BigQuery request.

`tests/local_timeout.rs` (`--features real-transport`, kumosql-bq's `ReqwestTransport` with
`no_proxy` against a 127.0.0.1 server that accepts and never answers):

* metadata reads time out and are retried exactly up to the limit, within a bounded time;
* a timed-out `jobs.query` is not sent again (one connection);
* token exchanges time out within their limit;
* other hosts, ports and the metadata server are refused before a connection is made;
* errors carry neither the project, the token nor the address.

Results on this host (`cargo test --locked --features real-transport`, 3 m 49 s including the
build): 4 unit tests, 17 boundary tests and 4 local timeout tests passed; the timeout tests took
1.0 s.

## Limits

* The prototype checks requests handed to the inner transport. Redirects and retries inside that
  transport are outside its control. Before production use, disable automatic redirects and
  retries or enforce the same destination and billing rules on every attempt.
* Follow-ups F1, F2 and F3 are tracked in #373, #374 and #375 respectively.

* Build times are single runs on a loaded machine; several probes were not built (disk space) and
  the C-based stacks could not be built at all here, so their compile cost is unknown rather than
  zero. Package counts and target sizes are the stable measures.
* Library behaviour is read from source at the pinned versions, not exercised: no candidate
  library was run, because each needs a C toolchain here and must not be pointed at real
  endpoints. `FakeLibrary` stands in for one at the `ExternalCredentials` boundary.
* The `token_uri` finding (F1) is about what a crafted credentials file can do; normal ADC files
  name Google's endpoint.
* Upstream metadata changes quickly; re-read crates.io before acting on version or MSRV figures.
