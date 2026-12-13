//! Timeouts through kumosql-bq's real `ReqwestTransport`, against a server on 127.0.0.1 that
//! accepts connections and never answers. Run with `--features real-transport`. Proxies are off,
//! so nothing leaves the machine.
#![cfg(feature = "real-transport")]

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bq_auth_transport_study::{Destinations, GuardedTransport, RetryPolicy};
use kumosql_bq::{BqTransport, ReqwestTransport, TransportError};
use serde_json::json;

/// Accepts and holds connections without ever replying; counts them.
struct SilentServer {
    port: u16,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SilentServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (count, done) = (accepted.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            let held: Mutex<Vec<TcpStream>> = Mutex::new(Vec::new());
            while !done.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        count.fetch_add(1, Ordering::SeqCst);
                        held.lock().unwrap().push(stream);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            port,
            accepted,
            stop,
            handle: Some(handle),
        }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for SilentServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn guarded(server: &SilentServer, attempts: u32) -> GuardedTransport<ReqwestTransport> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let base = server.base();
    let destinations =
        Destinations::local_for_tests(&format!("{base}/bigquery/v2"), &[&format!("{base}/token")]);
    let policy = RetryPolicy {
        max_attempts: attempts,
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(20),
    };
    GuardedTransport::new(ReqwestTransport::with_client(client), destinations, policy)
}

fn headers() -> Vec<(String, String)> {
    vec![(
        "Authorization".into(),
        "Bearer ya29.fake-local-token".into(),
    )]
}

fn assert_clean(error: &TransportError) {
    let text = error.to_string();
    for secret in ["secret-prj", "ya29.", "127.0.0.1", "refresh"] {
        assert!(!text.contains(secret), "{secret:?} leaked into {text:?}");
    }
}

/// Wait until the server has seen `n` connections (accepting runs on its own thread).
fn settle(server: &SilentServer, n: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.accepted.load(Ordering::SeqCst) < n && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(50));
    server.accepted.load(Ordering::SeqCst)
}

#[test]
fn metadata_reads_time_out_and_retry_up_to_the_limit() {
    let server = SilentServer::start();
    let transport = guarded(&server, 3);
    let started = Instant::now();
    let error = transport
        .get_json(
            &format!("{}/bigquery/v2/projects/secret-prj/datasets", server.base()),
            &headers(),
        )
        .unwrap_err();
    assert!(matches!(error, TransportError::Connect(_)));
    assert_clean(&error);
    assert_eq!(settle(&server, 3), 3);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "bounded: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_timed_out_jobs_query_is_never_sent_again() {
    let server = SilentServer::start();
    let transport = guarded(&server, 5);
    let body = json!({"query": "SELECT 1", "maximumBytesBilled": "10000000"});
    let error = transport
        .post_json(
            &format!("{}/bigquery/v2/projects/secret-prj/queries", server.base()),
            &headers(),
            &body,
        )
        .unwrap_err();
    assert_clean(&error);
    assert_eq!(
        settle(&server, 1),
        1,
        "the job may have started: one attempt only"
    );
}

#[test]
fn token_exchanges_time_out_within_the_limit() {
    let server = SilentServer::start();
    let transport = guarded(&server, 2);
    let form = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), "1//fake-refresh".to_string()),
    ];
    let error = transport
        .post_form(&format!("{}/token", server.base()), &[], &form)
        .unwrap_err();
    assert_clean(&error);
    assert_eq!(settle(&server, 2), 2);
}

#[test]
fn the_real_transport_is_refused_anywhere_else() {
    let server = SilentServer::start();
    let transport = guarded(&server, 3);
    for url in [
        "http://127.0.0.1:9/bigquery/v2/projects/p/datasets".to_string(),
        format!(
            "{}/computeMetadata/v1/instance/service-accounts/default/token",
            server.base()
        ),
        "http://metadata.google.internal/computeMetadata/v1/project/project-id".to_string(),
    ] {
        assert!(transport.get_json(&url, &headers()).is_err());
    }
    assert_eq!(settle(&server, 0), 0);
}
