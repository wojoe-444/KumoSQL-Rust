//! The Axum server: bound to `127.0.0.1` only, every request through the boundary of
//! [`crate::http`], API handlers on blocking threads so a long analysis never stalls a trivial
//! request, and a clean way to start and stop it from another program.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{request::Parts, Method};
use axum::response::Response;
use axum::Router;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::api::{self, ApiRequest};
use crate::app::{App, UiOptions};
use crate::console::Console;
use crate::http::{self, Reply};
use crate::{assets, live};

/// Why the server could not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiError(pub String);

impl std::fmt::Display for UiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UiError {}

impl From<std::io::Error> for UiError {
    fn from(error: std::io::Error) -> Self {
        UiError(format!("could not start local server: {error}"))
    }
}

/// Stops a running server from any thread (Ctrl+C, a closed stdin, an embedding program).
#[derive(Clone, Default)]
pub struct ShutdownHandle(Arc<Mutex<Option<oneshot::Sender<()>>>>);

impl ShutdownHandle {
    /// Ask the server to stop (once; later calls do nothing).
    pub fn shutdown(&self) {
        if let Some(sender) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = sender.send(());
        }
    }
}

/// A running server.
pub struct UiServer {
    app: Arc<App>,
    addr: SocketAddr,
    stop: ShutdownHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for UiServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiServer")
            .field("addr", &self.addr)
            .finish()
    }
}

impl UiServer {
    /// Load what the options ask for, bind `127.0.0.1:<port>` (`0`: a free port) and serve on a
    /// background thread. Returns once the server is listening.
    pub fn start(options: UiOptions) -> Result<UiServer, UiError> {
        Self::start_with(options, false)
    }

    fn start_with(options: UiOptions, ctrl_c: bool) -> Result<UiServer, UiError> {
        options.validate().map_err(UiError)?;
        let home = options
            .home
            .clone()
            .unwrap_or_else(kumosql_core::paths::data_dir);
        std::fs::create_dir_all(&home)
            .map_err(|e| UiError(format!("could not create {}: {e}", home.display())))?;
        let console = Console::new(Some(home.join("ui.log")), options.console);
        console.set_verbose(options.verbose);
        console.set_names_visible(options.no_redact);
        let app = Arc::new(
            App::new(&home, options.connections.clone(), console)
                .with_git(options.git_options.clone()),
        );
        app.redactor.set_enabled(!options.no_redact);
        if let Some(url) = &options.git {
            let loaded = live::load_git(&app, url, options.branch.as_deref(), options.refresh)
                .map_err(UiError)?;
            app.console
                .say(&format!("Loaded repository ({} files)", loaded.files));
        }
        if let Some(root) = &options.project {
            // with the scheduled-job SQL beside it, and the views it reads (their definitions
            // only when the schema lookup is on in Settings)
            let loaded = live::load_folder_with(&app, root, &options.job_sql)
                .map_err(|e| UiError(format!("could not load project: {e}")))?;
            let steps = loaded
                .pipeline
                .models
                .values()
                .filter(|m| m.job_id.is_some())
                .count();
            if !options.job_sql.is_empty() {
                app.console.say(&format!(
                    "Loaded job SQL beside the project ({steps} job steps)"
                ));
            }
        }
        if let Some(jobs) = &options.jobs {
            let text = std::fs::read_to_string(jobs)
                .map_err(|e| UiError(format!("could not load --jobs: {e}")))?;
            let count = live::load_job_history(
                &app,
                &Value::String(text),
                &Value::String(jobs.display().to_string()),
            )
            .map_err(|e| UiError(format!("could not load --jobs: {e}")))?;
            app.console.say(&format!("Loaded {count} jobs"));
        }
        let listener = std::net::TcpListener::bind(("127.0.0.1", options.port))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        app.set_port(addr.port());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("kumosql-ui")
            .enable_all()
            .build()?;
        let (sender, receiver) = oneshot::channel::<()>();
        let stop = ShutdownHandle(Arc::new(Mutex::new(Some(sender))));
        let serving = Arc::clone(&app);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let thread = std::thread::Builder::new()
            .name("kumosql-ui-server".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let listener = match tokio::net::TcpListener::from_std(listener) {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(()));
                    let router = Router::new().fallback(dispatch).with_state(serving);
                    let stop_signal = async move {
                        if ctrl_c {
                            tokio::select! {
                                _ = receiver => {}
                                _ = tokio::signal::ctrl_c() => {}
                            }
                        } else {
                            let _ = receiver.await;
                        }
                    };
                    let _ = axum::serve(listener, router)
                        .with_graceful_shutdown(stop_signal)
                        .await;
                });
                runtime.shutdown_timeout(Duration::from_secs(2));
            })
            .map_err(UiError::from)?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(UiError(format!("could not start local server: {e}"))),
            Err(_) => return Err(UiError("could not start local server".into())),
        }
        let started = UiServer {
            app: Arc::clone(&app),
            addr,
            stop,
            thread: Some(thread),
        };
        if options.autoload && options.project.is_none() && options.git.is_none() {
            // connected repositories reload in the background, after the server is listening
            let worker = Arc::clone(&app);
            let _ = std::thread::Builder::new()
                .name("kumosql-repo-autoload".into())
                .spawn(move || {
                    let _busy = worker.live.busy("Reloading the connected repository");
                    api::autoload(&worker);
                });
        }
        Ok(started)
    }

    pub fn app(&self) -> &Arc<App> {
        &self.app
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// `http://127.0.0.1:<port>/`.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port())
    }

    /// The session secret the pages carry.
    pub fn session_token(&self) -> &str {
        self.app.session_token()
    }

    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.stop.clone()
    }

    /// Stop serving and wait for the server thread.
    pub fn shutdown(mut self) {
        self.stop.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// Wait until something stops the server.
    pub fn wait(mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for UiServer {
    fn drop(&mut self) {
        self.stop.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Run the UI as the terminal command does: print `PORT <n>` first when asked, the banner, open
/// a browser unless told not to, stop on Ctrl+C (or, when asked, when standard input closes).
pub fn run(options: UiOptions) -> Result<(), UiError> {
    // the UI saves settings, also when a program that embeds it calls `run` itself (KumoSQL #964:
    // only KumoSQL's commands, the UI and programs that opted in change the real saved state)
    kumosql_core::state::allow_writes(true);
    let server = UiServer::start_with(options.clone(), true)?;
    if options.print_port {
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = writeln!(out, "PORT {}", server.port());
        let _ = out.flush();
    }
    let url = server.url();
    for line in crate::console::banner(&url, &server.app.data_dir(), server.app.console.log_path())
    {
        server.app.console.say(&line);
    }
    if !options.no_browser {
        let target = url.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            open_browser(&target);
        });
    }
    if options.exit_on_stdin_close {
        stop_when_stdin_closes(server.shutdown_handle(), std::io::stdin());
    }
    server.wait();
    Ok(())
}

/// Stop the server once `stream` reaches end of file (anything read is discarded): a program
/// that starts the UI keeps the pipe open for as long as it lives.
pub fn stop_when_stdin_closes<R: std::io::Read + Send + 'static>(
    handle: ShutdownHandle,
    mut stream: R,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("stdin-watch".into())
        .spawn(move || {
            let mut buffer = [0u8; 65536];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            handle.shutdown();
        })
        .expect("a thread for the stdin watcher")
}

fn open_browser(url: &str) {
    let mut command = if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    let _ = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

// ------------------------------------------------------------------------ dispatch

async fn dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_string();
    let query = parts.uri.query().unwrap_or("").to_string();
    let reply = route(&app, &parts, body, &path, &query).await;
    app.console
        .request(parts.method.as_str(), &path, &query, reply.status);
    http::into_response(reply)
}

/// Read and drop a small body before answering early, so closing the connection does not turn
/// into a TCP reset that destroys the answer before the client reads it.
async fn discard(body: Body, parts: &Parts) {
    let small = http::content_length(&parts.headers).is_some_and(|n| n > 0 && n <= 64 * 1024);
    if small {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(body, 64 * 1024),
        )
        .await;
    }
}

async fn route(app: &Arc<App>, parts: &Parts, body: Body, path: &str, query: &str) -> Reply {
    if let Err(message) = http::check_boundary(
        &parts.method,
        path,
        &parts.headers,
        app.port(),
        app.session_token(),
    ) {
        discard(body, parts).await;
        return Reply::error(403, message).closing();
    }
    let method = parts.method.clone();
    if method == Method::GET {
        if http::is_api(path) {
            let request = ApiRequest {
                method,
                path: path.to_string(),
                query: http::parse_query(query),
                body: Value::Null,
            };
            return blocking(app, request).await;
        }
        return match assets::lookup(path) {
            Some(asset) => Reply::bytes(
                200,
                asset.content_type,
                assets::page_with_token(asset, app.session_token()),
            ),
            None => Reply::error(404, "not found"),
        };
    }
    if method != Method::PUT && method != Method::POST {
        discard(body, parts).await;
        return Reply::error(501, "unsupported method").closing();
    }
    let Some(limit) = api::body_limit(&method, path) else {
        discard(body, parts).await;
        return Reply::error(404, "not found").closing();
    };
    if http::media_type(&parts.headers) != "application/json" {
        discard(body, parts).await;
        return Reply::error(415, "send application/json").closing();
    }
    let Some(length) = http::content_length(&parts.headers) else {
        return Reply::error(411, "Content-Length is required").closing();
    };
    if length > limit {
        return Reply::error(413, "request is too large").closing();
    }
    let bytes = match axum::body::to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(e) => return Reply::error(400, e.to_string()).closing(),
    };
    let payload: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(e) => return Reply::error(400, e.to_string()),
    };
    let request = ApiRequest {
        method,
        path: path.to_string(),
        query: http::parse_query(query),
        body: payload,
    };
    blocking(app, request).await
}

async fn blocking(app: &Arc<App>, request: ApiRequest) -> Reply {
    let worker = Arc::clone(app);
    let failure = match tokio::task::spawn_blocking(move || {
        crate::console::catch(|| api::handle(&worker, &request))
    })
    .await
    {
        Ok(Ok(reply)) => return reply,
        Ok(Err(failure)) => failure,
        Err(error) => crate::console::Failure::of_error(&error),
    };
    // the panic's message (which can hold SQL, a table or a folder) is never logged or answered
    let place = app.console.report_failure(
        "request handling failed (the browser got an error)",
        &failure.with_code("KS-REQUEST"),
    );
    Reply::error(
        500,
        format!("the request failed unexpectedly at {place}; see ui.log"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_command_opts_in_to_saving_settings() {
        kumosql_core::state::allow_writes(false);
        let home = tempfile::tempdir().unwrap();
        // returns before any server starts
        let error = run(UiOptions {
            job_sql: vec![home.path().join("jobs")],
            ..UiOptions::isolated(home.path())
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "--job-sql needs --project");
        if std::env::var_os("KUMOSQL_HOME").is_none() {
            // a test binary is no KumoSQL command, so only the opt-in allows writes here
            assert!(kumosql_core::state::writes_allowed());
        }
    }
}
