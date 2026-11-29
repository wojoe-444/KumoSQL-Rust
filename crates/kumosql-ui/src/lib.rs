//! The local KumoSQL browser UI: an Axum server bound to `127.0.0.1`, the embedded frontend, the
//! project/graph/cost/change-report/settings API and an end-to-end smoke test.
//!
//! * [`server`]: [`UiServer::start`] binds a port (`0` lets the system pick one) and serves on a
//!   background thread, so another program (the `kumosql` CLI, a test, an app that embeds the UI)
//!   can start, query and stop it; [`run`] is the terminal command (`PORT <n>` first with
//!   `print_port`, the banner, a browser unless `no_browser`, Ctrl+C or a closed stdin to stop).
//! * [`http`]: the local request boundary. Only `Host: 127.0.0.1|localhost|[::1]:<port>`;
//!   `Origin` must be this server on writes; every `/api` call carries the per-process
//!   `X-KumoSQL-Session` secret the pages embed; JSON writes need `application/json`; every answer
//!   has a restrictive CSP with `frame-ancestors 'none'`, `Cache-Control: no-store` and
//!   `X-Content-Type-Options: nosniff`, and never a CORS header.
//! * [`assets`]: every page, stylesheet and script, and the vendored Cytoscape.js, compiled into
//!   the binary.
//! * [`api`], [`live`], [`insights`], [`settings`], [`equivalences`], [`github`]: the endpoints.
//!   A project loads in two stages: the graph is served as soon as the models are parsed, and the
//!   slow repeated-work and shared-logic searches run on a background thread (`GET /api/status`).
//!   A `--project` folder can bring scheduled-job SQL beside it ([`UiOptions::job_sql`]); a view
//!   the saved BigQuery catalog knows stops lineage as `opaque_view`, and its definition is read
//!   only behind the schema-lookup opt-in ([`live::with_views`]). The saved crosswalk
//!   (`equivalences.json`, `crosswalk.json`) is `kumosql_analysis::equivalences`'.
//! * [`console`]: the console and `ui.log`; an unexpected failure (a panic in a request or a
//!   background task) is logged once with its kind and place, never its message
//!   ([`console::Console::log_failure`]).
//! * [`smoke`]: the laptop-replica smoke test over a fixture project, fully offline; with
//!   `--browser` it also drives a real, already installed Chromium-based browser ([`browser`], over
//!   the DevTools protocol, no extra crate), and git cannot use SSH during it unless `--allow-ssh`
//!   (a setting of that run's git calls only, never of the environment).
//! * [`redact`], [`diagnose`]: names in the local log are placeholders (`repo#1`) unless
//!   `--no-redact`, credentials never appear, and the private placeholder map behind them is read
//!   by `kumosql ui --lookup`; `kumosql ui --diagnose-repo` prints one bounded, always-redacted
//!   trace of a git load.
//!
//! Engineering rules: nothing is written into a user's project folder, settings and caches live
//! in the configured home folder ([`UiOptions::isolated`] for tests), BigQuery and GitHub are
//! contacted only when a request asks for them, and outputs are deterministic.
//!
//! ```no_run
//! use kumosql_ui::{UiOptions, UiServer};
//!
//! let home = std::env::temp_dir().join("kumosql-ui-example");
//! let server = UiServer::start(UiOptions::isolated(&home)).unwrap();
//! println!("listening on {} with session {}", server.url(), server.session_token());
//! server.shutdown();
//! ```

#![allow(clippy::too_many_arguments, clippy::type_complexity)]

pub mod api;
pub mod app;
pub mod assets;
pub mod browser;
pub mod client;
pub mod console;
pub mod diagnose;
pub mod equivalences;
pub mod github;
pub mod http;
pub mod insights;
pub mod live;
pub mod redact;
pub mod server;
pub mod settings;
pub mod smoke;

pub use app::{App, BigQueryAccess, Connections, UiOptions, DEFAULT_PORT};
pub use browser::BrowserMode;
pub use http::{CONTENT_SECURITY_POLICY, SESSION_HEADER};
pub use redact::Redactor;
pub use server::{run, stop_when_stdin_closes, ShutdownHandle, UiError, UiServer};
pub use smoke::{SmokeOptions, SmokeReport, SmokeStep};
