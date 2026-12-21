#[path = "calculator.rs"]
mod calculator;

use crate::error::{err, AppResult};
use crate::session::STATELESS_WEB;
use crate::ui;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    HeaderValue, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, RETRY_AFTER,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::json;
use std::convert::Infallible;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::timeout;

const APP_CONFIG: &str = include_str!("../../astronomy_observer/config.yaml");
const TARGET_IMAGE_SCRIPT: &str = include_str!("../../astronomy_observer/web/target-images.js");
const MAX_BODY: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 32;
const MAX_SNAPSHOTS: usize = 2;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(120);
static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

type WebResponse = Response<Full<Bytes>>;

struct WebState {
    index: String,
    temp_root: PathBuf,
    config_dir: PathBuf,
    snapshots: Arc<Semaphore>,
}

fn app_version() -> String {
    APP_CONFIG
        .lines()
        .find_map(|line| line.trim().strip_prefix("version:"))
        .map(|value| value.trim().trim_matches('"').to_string())
        .unwrap_or_else(|| "development".to_string())
}

fn response(status: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> WebResponse {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header(CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer")
        .body(Full::new(body.into()))
        .expect("static response headers are valid")
}

fn json_response(status: StatusCode, value: serde_json::Value) -> WebResponse {
    response(status, "application/json; charset=utf-8", value.to_string())
}

fn html_response(body: String) -> WebResponse {
    let mut response = response(StatusCode::OK, "text/html; charset=utf-8", body);
    response.headers_mut().insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https://upload.wikimedia.org; connect-src 'self' https://en.wikipedia.org https://commons.wikimedia.org; frame-ancestors 'self'"),
    );
    response
}

fn javascript_response() -> WebResponse {
    let mut response = response(
        StatusCode::OK,
        "text/javascript; charset=utf-8",
        TARGET_IMAGE_SCRIPT,
    );
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=604800"),
    );
    response
}

fn object_asset_response(name: &str) -> Option<WebResponse> {
    if name.is_empty()
        || name.contains("..")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return None;
    }
    let content_type = if name.ends_with(".webp") {
        "image/webp"
    } else if name.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if name.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if name.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        return None;
    };
    let data =
        fs::read(Path::new("/usr/share/astronomy-observer/object-images").join(name)).ok()?;
    let mut response = response(StatusCode::OK, content_type, data);
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=604800"),
    );
    Some(response)
}

fn request_work_dir(root: &Path) -> PathBuf {
    let id = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    root.join(format!("{}-{id}", std::process::id()))
}

async fn handle_snapshot<B>(body: B, state: Arc<WebState>) -> WebResponse
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let Ok(permit) = Arc::clone(&state.snapshots).try_acquire_owned() else {
        let mut response = json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "snapshot capacity reached; retry shortly"}),
        );
        response
            .headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from_static("5"));
        return response;
    };
    let body = match timeout(READ_TIMEOUT, Limited::new(body, MAX_BODY).collect()).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(_)) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"error": "request body too large or unreadable"}),
            )
        }
        Err(_) => {
            return json_response(
                StatusCode::REQUEST_TIMEOUT,
                json!({"error": "request body timed out"}),
            )
        }
    };
    let input: calculator::SnapshotInput = match serde_json::from_slice(&body) {
        Ok(input) => input,
        Err(_) => return json_response(StatusCode::BAD_REQUEST, json!({"error": "invalid JSON"})),
    };
    if let Err(error) = calculator::validate(&input) {
        return json_response(StatusCode::BAD_REQUEST, json!({"error": error}));
    }

    // A disconnected client must not free a slot while its calculation still runs.
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let work_dir = request_work_dir(&state.temp_root);
        let result = calculator::calculate(input, &work_dir, &state.config_dir);
        let _ = fs::remove_dir_all(&work_dir);
        result
    })
    .await;
    match result {
        Ok(Ok(snapshot)) => json_response(StatusCode::OK, snapshot),
        Ok(Err(error)) => {
            eprintln!("web calculation failed: {error}");
            json_response(
                StatusCode::BAD_GATEWAY,
                json!({"error": "snapshot calculation failed"}),
            )
        }
        Err(error) => {
            eprintln!("web calculation worker failed: {error}");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "snapshot calculation failed"}),
            )
        }
    }
}

async fn handle_request(
    request: Request<Incoming>,
    state: Arc<WebState>,
) -> Result<WebResponse, Infallible> {
    let response = match (request.method(), request.uri().path()) {
        (&Method::GET, "/" | "/index.html") => html_response(state.index.clone()),
        (&Method::GET, "/target-images.js") => javascript_response(),
        (&Method::GET, path) if path.starts_with("/object-images/") => {
            object_asset_response(path.trim_start_matches("/object-images/"))
                .unwrap_or_else(not_found)
        }
        (&Method::GET, "/health") => response(StatusCode::OK, "text/plain", "ok"),
        (&Method::GET, "/api/platform") => json_response(
            StatusCode::OK,
            json!({
                "platform": "web",
                "version": app_version(),
                "shared_runtime": true,
                "stateless": STATELESS_WEB
            }),
        ),
        (&Method::POST, "/api/web/snapshot") => handle_snapshot(request.into_body(), state).await,
        (&Method::POST, "/api/refresh") => {
            json_response(StatusCode::ACCEPTED, json!({"accepted": true}))
        }
        _ => not_found(),
    };
    Ok(response)
}

fn not_found() -> WebResponse {
    response(StatusCode::NOT_FOUND, "text/plain", "not found")
}

pub fn run() -> AppResult<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|value| value == "--self-test") {
        let html = ui::web_index()?;
        if !html.contains("api/web/snapshot")
            || !html.contains("web-location-lat")
            || !html.contains("target-images.js?v=0.3.6")
        {
            return Err(err("standalone web interface self-test failed"));
        }
        println!("web self-test passed");
        return Ok(());
    }

    let port = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(8080);
    let temp_root = PathBuf::from(
        std::env::var("ASTRONOMY_TEMP_DIR")
            .unwrap_or_else(|_| "/tmp/astronomy-observer-web".to_string()),
    );
    let config_dir = PathBuf::from(
        std::env::var("ASTRONOMY_CONFIG_DIR").unwrap_or_else(|_| "/config".to_string()),
    );
    fs::create_dir_all(&temp_root)?;
    fs::create_dir_all(&config_dir)?;

    let state = Arc::new(WebState {
        index: ui::web_index()?,
        temp_root,
        config_dir,
        snapshots: Arc::new(Semaphore::new(MAX_SNAPSHOTS)),
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(serve(port, state))
}

async fn serve(port: u16, state: Arc<WebState>) -> AppResult<()> {
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    println!(
        "Astronomy Observer Web {} listening on port {port}",
        app_version()
    );

    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
            // Do not create a task or queue a connection when at capacity.
            continue;
        };
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let _permit = permit;
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(READ_TIMEOUT)
                .keep_alive(false)
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |request| handle_request(request, Arc::clone(&state))),
                );
            let _ = timeout(CONNECTION_TIMEOUT, connection).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Arc<WebState> {
        Arc::new(WebState {
            index: String::new(),
            temp_root: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            snapshots: Arc::new(Semaphore::new(MAX_SNAPSHOTS)),
        })
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn rejects_excess_snapshots_without_reading_the_body() {
        runtime().block_on(async {
            let state = state();
            let _active = state
                .snapshots
                .try_acquire_many(MAX_SNAPSHOTS as u32)
                .unwrap();
            let response = handle_snapshot(Full::new(Bytes::new()), Arc::clone(&state)).await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()[RETRY_AFTER], "5");
        });
    }

    #[test]
    fn rejects_oversized_and_invalid_bodies_and_releases_capacity() {
        runtime().block_on(async {
            let state = state();
            let response = handle_snapshot(
                Full::new(Bytes::from(vec![b' '; MAX_BODY + 1])),
                Arc::clone(&state),
            )
            .await;
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            let response =
                handle_snapshot(Full::new(Bytes::from_static(b"{}")), Arc::clone(&state)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(state.snapshots.available_permits(), MAX_SNAPSHOTS);
        });
    }
}
