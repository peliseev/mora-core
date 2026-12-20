// Copyright: Mora contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

//! mora-core: the open core of Mora. A multi-tenant Anki sync server and
//! the collection API (`/core/v1`) for the Mora gateway.
//!
//! This first version serves `GET /health` and enforces the service and
//! user headers. The Anki sync routes are the stock single-user server and
//! are mounted only when `SYNC_USER1` is set (development). Multi-tenancy
//! and `/core/v1` come next.

use std::env;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::time::Duration;

use anki::sync::http_server::SimpleServer;
use axum::extract::Request;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::middleware;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::Json;
use axum::Router;
use serde_json::json;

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
    let sync = if env::var("SYNC_USER1").is_ok() {
        let server = SimpleServer::new(&config.data).map_err(|e| format!("{e:?}"))?;
        Some(SimpleServer::mora_sync_router(Arc::new(server)))
    } else {
        None
    };
    let app = app(Arc::new(config.service_secret.clone()), sync);
    let addr = SocketAddr::from(([0, 0, 0, 0], config.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    println!("mora-core {VERSION} listening on {addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await
        .map_err(|e| e.to_string())
}

/// `/health` is open; everything else needs the service and user headers.
fn app(secret: Arc<String>, sync: Option<Router>) -> Router {
    let guarded = match sync {
        Some(sync) => sync,
        None => Router::new(),
    }
    .fallback(not_implemented)
    .layer(middleware::from_fn_with_state(secret, require_headers));
    Router::new().route("/health", get(health)).merge(guarded)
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

fn problem(status: StatusCode, code: &str, title: &str) -> Response {
    (
        status,
        [("content-type", "application/problem+json")],
        json!({"code": code, "title": title, "status": status.as_u16()}).to_string(),
    )
        .into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Canonical UUID text: 8-4-4-4-12 hex digits.
fn is_uuid(s: &str) -> bool {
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = app(Arc::new(SECRET.into()), None);
        tokio::spawn(async move { axum::serve(listener, app).await });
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

    #[test]
    fn uuid_check() {
        assert!(is_uuid(USER));
        assert!(!is_uuid("0193e600000070008000000000000001"));
        assert!(!is_uuid("0193e600-0000-7000-8000-00000000000g"));
        assert!(!is_uuid(""));
    }
}
