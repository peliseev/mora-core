// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! mora-core: the open core of Mora. A multi-tenant Anki sync server and
//! the collection API (`/core/v1`) for the Mora gateway.
//!
//! Serves `GET /health`, enforces the service and user headers, serves
//! Anki sync (`/sync`, `/msync`) and the collection API (`/core/v1`) for
//! the user in `X-Mora-User`, with collections under
//! `<MORA_DATA>/users/<uuid>/`. With `SYNC_USER1` set (development) the sync
//! routes are the stock Anki server with its own accounts instead, and
//! `/core/v1` is off.

// A handler's error is the HTTP response itself.
#![allow(clippy::result_large_err)]

mod api;
#[cfg(test)]
mod bench;
mod collection;
mod history;
mod ops;
mod problem;
mod reads;
mod render;
#[cfg(test)]
mod tests;
mod today;

use std::env;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anki::sync::http_server::mora::MORA_IDLE;
use anki::sync::http_server::SimpleServer;
use axum::extract::Request;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::middleware;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;
use axum::Json;
use axum::Router;
use serde_json::json;

use crate::api::Core;
use crate::api::CoreState;
use crate::problem::problem;

/// Core tag in the public repository, set at build time.
const VERSION: &str = match option_env!("MORA_CORE_VERSION") {
    Some(v) => v,
    None => "dev",
};

struct Config {
    port: u16,
    data: PathBuf,
    service_secret: String,
}

impl Config {
    fn from_env() -> Result<Config, String> {
        let service_secret = env::var("MORA_SERVICE_SECRET")
            .map_err(|_| "MORA_SERVICE_SECRET must be set".to_string())?;
        if service_secret.len() < 16 {
            return Err("MORA_SERVICE_SECRET must be at least 16 characters".into());
        }
        let port = match env::var("MORA_PORT") {
            Ok(p) => p.parse().map_err(|_| format!("bad MORA_PORT: {p}"))?,
            Err(_) => 8080,
        };
        let data = env::var("MORA_DATA")
            .unwrap_or_else(|_| "/data".into())
            .into();
        Ok(Config {
            port,
            data,
            service_secret,
        })
    }
}

fn main() {
    if env::args().nth(1).as_deref() == Some("--healthcheck") {
        process::exit(if healthcheck() { 0 } else { 1 });
    }
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mora-core: {e}");
            process::exit(2);
        }
    };
    if let Err(e) = run(config) {
        eprintln!("mora-core: {e}");
        process::exit(1);
    }
}

#[tokio::main]
async fn run(config: Config) -> Result<(), String> {
    let (server, sync, core) = if env::var("SYNC_USER1").is_ok() {
        let server = Arc::new(SimpleServer::new(&config.data).map_err(|e| format!("{e:?}"))?);
        (server.clone(), SimpleServer::mora_sync_router(server), None)
    } else {
        let server = Arc::new(SimpleServer::mora_new(&config.data));
        let core = Arc::new(Core {
            server: server.clone(),
        });
        (
            server.clone(),
            SimpleServer::mora_user_router(server),
            Some(core),
        )
    };
    tokio::spawn(close_idle(server));
    let app = app(Arc::new(config.service_secret.clone()), Some(sync), core);
    let addr = SocketAddr::from(([0, 0, 0, 0], config.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    println!("mora-core {VERSION} listening on {addr}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await
    .map_err(|e| e.to_string())
}

/// Closes collections nobody used for MORA_IDLE, once a minute.
async fn close_idle(server: Arc<SimpleServer>) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tick.tick().await;
        let server = server.clone();
        let _ = tokio::task::spawn_blocking(move || server.mora_close_idle(MORA_IDLE)).await;
    }
}

/// `/health` is open; everything else needs the service and user headers.
fn app(secret: Arc<String>, sync: Option<Router>, core: Option<CoreState>) -> Router {
    let mut guarded = sync.unwrap_or_default();
    if let Some(core) = core {
        guarded = guarded.merge(api::router(core));
    }
    let guarded = guarded
        .fallback(not_implemented)
        .layer(middleware::from_fn_with_state(secret, require_headers));
    Router::new()
        .route("/health", get(health))
        .merge(guarded)
        .layer(middleware::from_fn(log_request))
}

/// One line per request: method, path, status, time, `X-Request-Id` of the
/// gateway. Anki sync requests are logged too.
async fn log_request(req: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string();
    let resp = next.run(req).await;
    if path != "/health" {
        println!(
            "{method} {path} {} {}ms request_id={request_id}",
            resp.status().as_u16(),
            started.elapsed().as_millis()
        );
    }
    resp
}

/// SIGINT or SIGTERM (`docker stop`; as PID 1 the process gets no default
/// handler for it).
async fn shutdown() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
    }
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({"status": "ok", "version": VERSION}))
}

async fn not_implemented() -> Response {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "Not implemented yet.",
    )
}

/// The core trusts the gateway: it checks that the request came through it
/// (`X-Mora-Service`) and names a user (`X-Mora-User`), before any
/// collection is touched.
async fn require_headers(
    State(secret): State<Arc<String>>,
    headers: HeaderMap,
    req: Request,
    next: Next,
) -> Response {
    let service_ok = headers
        .get("x-mora-service")
        .map(|v| constant_time_eq(v.as_bytes(), secret.as_bytes()))
        .unwrap_or(false);
    if !service_ok {
        return problem(
            StatusCode::UNAUTHORIZED,
            "service_unauthorized",
            "Missing or wrong X-Mora-Service.",
        );
    }
    let user_ok = headers
        .get("x-mora-user")
        .and_then(|v| v.to_str().ok())
        .map(is_uuid)
        .unwrap_or(false);
    if !user_ok {
        return problem(
            StatusCode::UNAUTHORIZED,
            "user_invalid",
            "Missing X-Mora-User or not a UUID.",
        );
    }
    next.run(req).await
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Canonical UUID text: 8-4-4-4-12 hex digits.
pub(crate) fn is_uuid(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// For the container HEALTHCHECK: GET /health on the local port.
fn healthcheck() -> bool {
    let port = env::var("MORA_PORT").unwrap_or_else(|_| "8080".into());
    let Ok(mut stream) = TcpStream::connect(format!("127.0.0.1:{port}")) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    if stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut buf = [0u8; 12];
    stream.read_exact(&mut buf).is_ok() && buf.starts_with(b"HTTP/1.1 200")
}

#[cfg(test)]
mod test {
    use super::*;

    const SECRET: &str = "0123456789abcdef-test";
    const USER: &str = "0193e600-0000-7000-8000-000000000001";

    type Headers<'a> = &'a [(&'a str, &'a str)];

    async fn serve() -> String {
        serve_with(None).await
    }

    async fn serve_with(sync: Option<Router>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = app(Arc::new(SECRET.into()), sync, None);
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        format!("http://{addr}")
    }

    async fn get(url: &str, headers: &[(&str, &str)]) -> (u16, serde_json::Value) {
        let mut req = reqwest::Client::new().get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap())
    }

    #[tokio::test]
    async fn health_is_open() {
        let base = serve().await;
        let (status, body) = get(&format!("{base}/health"), &[]).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "ok");
    }

    #[tokio::test]
    async fn headers_are_checked_before_anything_else() {
        let base = serve().await;
        let url = format!("{base}/sync/meta");
        let cases: &[(Headers, u16, &str)] = &[
            (&[], 401, "service_unauthorized"),
            (
                &[("x-mora-service", "wrong-secret-0000")],
                401,
                "service_unauthorized",
            ),
            (&[("x-mora-service", SECRET)], 401, "user_invalid"),
            (
                &[("x-mora-service", SECRET), ("x-mora-user", "../etc")],
                401,
                "user_invalid",
            ),
            (
                &[("x-mora-service", SECRET), ("x-mora-user", USER)],
                503,
                "unavailable",
            ),
        ];
        for (headers, status, code) in cases {
            let (s, body) = get(&url, headers).await;
            assert_eq!(
                (s, body["code"].as_str().unwrap()),
                (*status, *code),
                "{headers:?}"
            );
        }
        let (s, _) = get(
            &format!("{base}/core/v1/today"),
            &[("x-mora-service", SECRET), ("x-mora-user", USER)],
        )
        .await;
        assert_eq!(s, 503);
    }

    // Anki behind the gateway: the user comes from X-Mora-User, the host
    // key is not checked. Without the header the request stops at the
    // headers check.
    #[tokio::test(flavor = "multi_thread")]
    async fn anki_syncs_as_header_user() {
        use anki::collection::CollectionBuilder;
        use anki::prelude::DeckId;
        use anki::sync::collection::normal::NormalSyncer;
        use anki::sync::http_client::HttpSyncClient;
        use anki::sync::login::SyncAuth;

        let data = tempfile::tempdir().unwrap();
        let server = Arc::new(SimpleServer::mora_new(data.path()));
        let base = serve_with(Some(SimpleServer::mora_user_router(server))).await;

        let (s, body) = get(&format!("{base}/sync/meta"), &[("x-mora-service", SECRET)]).await;
        assert_eq!((s, body["code"].as_str().unwrap()), (401, "user_invalid"));

        let client_dir = tempfile::tempdir().unwrap();
        let mut col = CollectionBuilder::new(client_dir.path().join("collection.anki2"))
            .build()
            .unwrap();
        let nt = col.get_notetype_by_name("Basic").unwrap().unwrap();
        let mut note = nt.new_note();
        note.set_field(0, "front").unwrap();
        col.add_note(&mut note, DeckId(1)).unwrap();

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-mora-service", SECRET.parse().unwrap());
        headers.insert("x-mora-user", USER.parse().unwrap());
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap();
        let auth = SyncAuth {
            hkey: "checked-by-accounts".into(),
            endpoint: Some(format!("{base}/").parse().unwrap()),
            io_timeout_secs: None,
        };
        // The server collection is new: Anki is told to make a full sync.
        NormalSyncer::new(&mut col, HttpSyncClient::new(auth.clone(), client.clone()))
            .sync()
            .await
            .unwrap();
        col.full_upload(auth, client).await.unwrap();
        assert!(data
            .path()
            .join("users")
            .join(USER)
            .join("collection.anki2")
            .exists());
    }

    #[test]
    fn uuid_check() {
        assert!(is_uuid(USER));
        assert!(!is_uuid("0193e600000070008000000000000001"));
        assert!(!is_uuid("0193e600-0000-7000-8000-00000000000g"));
        assert!(!is_uuid(""));
    }
}
