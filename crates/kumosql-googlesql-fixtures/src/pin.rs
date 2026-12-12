//! The upstream source the fixtures are pinned to.

/// The upstream repository (formerly ZetaSQL).
pub const UPSTREAM_REPOSITORY: &str = "https://github.com/google/googlesql";

/// The archived pin shared by the historical type, conformance, expected-results and behaviour evals.
pub const PIN_COMMIT: &str = "d82db99a923a46571f543a13899dc791a7b6f743";

/// Where the compliance test files live inside the upstream repository.
pub const TESTDATA_DIR: &str = "googlesql/compliance/testdata";

/// The upstream licence. The repository has no NOTICE file at the pin.
pub const LICENSE_SPDX: &str = "Apache-2.0";

/// The number of `.test` files at the pin.
pub const FILE_COUNT: usize = 285;

/// The compliance driver's default time zone, used when neither the file nor the case sets one.
/// BigQuery's default is UTC, so a scorer comparing with BigQuery semantics must account for it.
pub const COMPLIANCE_DEFAULT_TIME_ZONE: &str = "America/Los_Angeles";

/// The archived Python repository that held the manifest and fixtures this crate recovers.
pub const HISTORICAL_SOURCE: &str =
    "https://github.com/walterogozaly/KumoSQL/tree/6ab36e9ae414f5a9bdc67a2a4be4c9569ddd3b29";
