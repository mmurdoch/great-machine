//! The loopback HTTP API and static files, restricted to this application's own origin.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::engine::{Engine, EngineError};
use crate::store::Labels;

pub fn frontend_directory() -> std::io::Result<PathBuf> {
    let directory = std::env::current_dir()?.join("dist");
    let entry = directory.join("index.html");
    if !entry.try_exists()? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Frontend files are missing. Run `npm run build:web`.",
        ));
    }
    Ok(directory)
}

#[derive(Clone)]
struct App {
    engine: Arc<Engine>,
    web: PathBuf,
    hosts: [String; 2],
}

pub fn router(engine: Arc<Engine>, web: PathBuf, port: u16) -> Router {
    let app = App {
        engine,
        web,
        hosts: [format!("127.0.0.1:{port}"), format!("localhost:{port}")],
    };
    Router::new()
        .route("/api/dashboard", get(dashboard))
        .route("/api/repositories", post(add))
        .route("/api/repositories/available", get(available))
        .route("/api/repositories/{id}", delete(remove))
        .route("/api/labels", put(set_labels))
        .fallback(get(file))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

/// Rejects other hosts (DNS rebinding), other origins, and unmarked changes.
async fn guard(State(app): State<App>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let host_allowed = text("host").is_some_and(|host| app.hosts.iter().any(|h| h == host));
    let origin = headers.get(header::ORIGIN).map(|value| {
        value
            .to_str()
            .ok()
            .and_then(|origin| origin.strip_prefix("http://"))
            .is_some_and(|host| app.hosts.iter().any(|h| h == host))
    });
    let api = request.uri().path().starts_with("/api/");
    let cross_site =
        api && text("sec-fetch-site").is_some_and(|site| site != "same-origin" && site != "none");
    let changes = !matches!(*request.method(), Method::GET | Method::HEAD);
    let unmarked = changes && (origin != Some(true) || text("x-great-machine") != Some("1"));

    let mut response = if !host_allowed || origin == Some(false) || cross_site || unmarked {
        (StatusCode::FORBIDDEN, Json(json!({"error": "Forbidden"}))).into_response()
    } else {
        next.run(request).await
    };
    secure(response.headers_mut());
    response
}

fn secure(headers: &mut HeaderMap) {
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

#[derive(Deserialize)]
struct Period {
    days: u32,
    start: i64,
}

async fn dashboard(State(app): State<App>, Query(period): Query<Period>) -> Response {
    respond(app.engine.dashboard(period.days, period.start))
}

#[derive(Deserialize)]
struct NewRepository {
    repository: String,
}

async fn add(State(app): State<App>, Json(new): Json<NewRepository>) -> Response {
    respond(
        app.engine
            .add_repository(&new.repository)
            .await
            .map(|()| json!({})),
    )
}

async fn remove(State(app): State<App>, Path(id): Path<i64>) -> Response {
    respond(app.engine.remove_repository(id).map(|()| json!({})))
}

async fn set_labels(State(app): State<App>, Json(labels): Json<Labels>) -> Response {
    respond(app.engine.set_labels(&labels).map(|()| json!({})))
}

async fn available(State(app): State<App>) -> Response {
    respond(app.engine.available_repositories().await)
}

fn respond(result: Result<serde_json::Value, EngineError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            let status = match error {
                EngineError::NoIdentity => StatusCode::SERVICE_UNAVAILABLE,
                EngineError::InvalidRequest(_) => StatusCode::BAD_REQUEST,
                EngineError::GitHub(_) => StatusCode::BAD_GATEWAY,
                EngineError::Stopped => StatusCode::CONFLICT,
                EngineError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(json!({"error": error.to_string()}))).into_response()
        }
    }
}

async fn file(State(app): State<App>, uri: Uri) -> Response {
    let name = match uri.path() {
        "/" => "index.html",
        path => path.trim_start_matches('/'),
    };
    let script = name.strip_suffix(".js").is_some_and(|stem| {
        !stem.is_empty() && stem.chars().all(|c| c.is_ascii_lowercase() || c == '-')
    });
    let kind = match name {
        "index.html" => "text/html; charset=utf-8",
        "styles.css" => "text/css; charset=utf-8",
        _ if script => "text/javascript; charset=utf-8",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match std::fs::read(app.web.join(name)) {
        Ok(content) => ([(header::CONTENT_TYPE, kind)], content).into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            "Frontend files are missing. Run `npm run build:web`.",
        )
            .into_response(),
    }
}
