mod app;
mod blocking;
mod config;
mod db;
mod dlp;
mod error;
use crate::db::LogManager;
use crate::error::not_found;
mod handlers;
mod middleware;
mod providers;
mod ssrf;
mod utils;

pub(crate) use blocking::run_blocking;

#[cfg(test)]
mod test_utils;

use axum::extract::{DefaultBodyLimit, Request};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{Router, delete, get, post, put};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::signal::unix::SignalKind;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::info;

use handlers::analytics::{model_dist, requests, token_dist, tokens};
use handlers::apikeys::{create_api_key, delete_api_key, list_api_keys, update_api_key};
use handlers::logs::list_proxy_logs;
use handlers::models::{create_model, delete_model, get_model, list_models, update_model};
use handlers::providers::{
    create_provider, delete_provider, get_provider, list_provider_types, list_providers,
    update_provider,
};
use handlers::proxy::{
    chat_completions, completions, embeddings, health, list_models_proxy, responses,
};
use handlers::stats::overview_stats;
use middleware::{access_log_middleware, auth_middleware};

/// How many blocking threads the runtime may keep.
///
/// Sized by what shares the pool rather than by `reader_pool_size`: only a few
/// of these threads can ever make progress - SQLite hands out
/// `reader_pool_size` connections plus one writer, and everything past that
/// blocks on a mutex - so the number that matters is how much room the
/// *other* consumers need. Those are `tokio::fs` reads for the static bundle,
/// `lookup_host` for an SSRF check that missed the DNS cache, the periodic
/// cache sweep and the shutdown flush.
///
/// It is a ceiling, not a reservation: the queue behind it is unbounded and
/// [`run_blocking`] waits up to 30s before giving up, so a full pool delays
/// callers toward that timeout instead of refusing them. The concurrency gates
/// in `AppState` are what keep callers out of that queue in the first place.
///
/// Well below tokio's default of 512, which let a slow query park hundreds of
/// threads - each with its own stack - on those few connections.
const BLOCKING_THREADS: usize = 64;

fn main() {
    let config_path = parse_config_path();
    let config = match config::ConfigApp::new(config_path.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to load config: {e}");
            std::process::exit(1);
        }
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(BLOCKING_THREADS)
        .build()
        .unwrap_or_else(|e| {
            eprintln!("Failed to start the tokio runtime: {e}");
            std::process::exit(1);
        });

    runtime.block_on(run(config));
}

async fn run(config: config::ConfigApp) {
    init_logging(&config.log);
    // After `init_logging` on purpose: the config is parsed in `main`, before a
    // tracing subscriber exists, so a warning emitted there is lost.
    config::warn_unused_env_overrides(&config);

    let state = match app::AppState::new(config.clone(), BLOCKING_THREADS) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Init failed: {}", e);
            std::process::exit(1);
        }
    };
    let log_manager = state.log_manager.clone();
    let shutdown_token = state.shutdown_token.clone();
    let graceful_timeout = Duration::from_secs(config.server.graceful_timeout_secs);

    let app = build_app(state);

    let addr: SocketAddr = format!("{}:{}", config.server.host, config.server.port)
        .parse()
        .expect("Invalid host:port");

    info!("ait starting on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| {
            tracing::error!("Failed to bind to {}: {}", addr, e);
            std::process::exit(1);
        });

    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let token = shutdown_token.clone();
        async move {
            token.cancelled().await;
        }
    })
    .into_future();

    tokio::pin!(server);

    let shutdown_watcher = async {
        // Docker, Kubernetes and systemd stop the container with SIGTERM;
        // without this handler the process dies immediately and the log
        // worker's unflushed buffer is lost.
        let mut sigterm = tokio::signal::unix::signal(SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
        tracing::info!("Shutdown requested, waiting for in-flight requests...");
        shutdown_token.cancel();

        let mut sigterm = tokio::signal::unix::signal(SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::time::sleep(graceful_timeout) => {
                tracing::warn!("Graceful shutdown timeout, forcing exit");
                shutdown_logging(&log_manager).await;
                std::process::exit(0);
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::warn!("Forced shutdown via Ctrl+C");
                shutdown_logging(&log_manager).await;
                std::process::exit(0);
            }
            _ = sigterm.recv() => {
                tracing::warn!("Forced shutdown via SIGTERM");
                shutdown_logging(&log_manager).await;
                std::process::exit(0);
            }
        }
    };

    tokio::select! {
        result = &mut server => {
            result.unwrap_or_else(|e| {
                tracing::error!("Server error: {}", e);
                std::process::exit(1);
            });
        }
        _ = shutdown_watcher => {}
    }

    shutdown_logging(&log_manager).await;
}

/// Flush and join the log workers without stalling the runtime.
///
/// `LogManager::shutdown` joins the log worker and every analytics worker,
/// and each of those can hold a thread until the DuckDB query timeout
/// expires - up to a minute by default, several times over with the analytics
/// pool. Blocking a worker thread for that long takes it out of rotation while
/// in-flight requests are still being served.
///
/// `block_in_place` tells the runtime to move other tasks elsewhere for the
/// duration. It needs the multi-thread runtime, which `main` builds below.
async fn shutdown_logging(log_manager: &LogManager) {
    tokio::task::block_in_place(|| log_manager.shutdown());
}

fn parse_config_path() -> Option<String> {
    parse_config_path_from(std::env::args())
}

/// Testable core of `parse_config_path`: walk the argument list and return the
/// value following `-c`/`--config`, if present.
fn parse_config_path_from<I: Iterator<Item = String>>(mut args: I) -> Option<String> {
    args.next(); // skip program name
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config" => {
                return args.next().or_else(|| {
                    tracing::error!("-c/--config requires a path argument");
                    std::process::exit(1);
                });
            }
            _ => {}
        }
    }
    None
}

fn parse_level(s: &str) -> tracing::Level {
    match s.to_lowercase().as_str() {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "info" => tracing::Level::INFO,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    }
}

fn init_logging(cfg: &config::LogConfig) {
    let filter = format!("info,ait={},axum={}", cfg.level, cfg.axum);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| filter.into()),
        )
        .init();
}

/// Let browser clients read the correlation id from a failed response.
fn expose_headers() -> [header::HeaderName; 1] {
    [header::HeaderName::from_static("x-request-id")]
}

/// How long a browser may reuse a preflight result.
///
/// Without it every cross-origin call re-runs the OPTIONS exchange, even
/// though the allowed methods and headers are fixed for the life of the
/// process.
const CORS_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

fn cors_layer(allowed_origins: &[String], allow_credentials: bool) -> CorsLayer {
    let methods = [Method::GET, Method::POST, Method::PUT, Method::DELETE];
    let headers = [
        header::AUTHORIZATION,
        header::CONTENT_TYPE,
        header::ACCEPT,
        header::COOKIE,
        header::HeaderName::from_static("x-requested-with"),
    ];

    if allowed_origins.is_empty() {
        // No `max_age` here on purpose: no origin is allowed, so a preflight
        // always fails and there is nothing for a client to cache.
        return CorsLayer::new()
            .allow_origin(AllowOrigin::list(Vec::<HeaderValue>::new()))
            .allow_methods(methods)
            .allow_headers(headers)
            .expose_headers(expose_headers());
    }

    if allowed_origins.iter().any(|o| o == "*") {
        // `ConfigApp::new` rejects `*` together with `cors_allow_credentials`,
        // so reaching this branch means credentials are off. Reflecting the
        // request Origin while allowing credentials would let any site read
        // authenticated responses, hence the hard failure at startup.
        return CorsLayer::permissive()
            .allow_methods(methods)
            .allow_headers(headers)
            .expose_headers(expose_headers())
            .max_age(CORS_MAX_AGE);
    }

    let origins: Vec<_> = allowed_origins
        .iter()
        .map(|o| {
            o.parse()
                .expect("Invalid origin in security.cors_allowed_origins")
        })
        .collect();
    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods(methods)
        .allow_headers(headers)
        .expose_headers(expose_headers())
        .allow_credentials(allow_credentials)
        .max_age(CORS_MAX_AGE)
}

/// Admin API payloads are small (provider / model / api-key metadata). Cap the
/// body so an oversized POST is rejected instead of being buffered in full;
/// the limit is checked inside the access-log layer so a 413 is still audited.
const ADMIN_MAX_BODY_BYTES: usize = 64 * 1024;

/// Ceiling on an admin request.
///
/// Every admin path is bounded underneath - `run_blocking` gives up after 30s,
/// the DuckDB workers after `analytics_timeout_secs` - so this only fires when
/// something is stuck despite those. Without it the request would wait for the
/// client to give up instead of answering.
const ADMIN_TIMEOUT_SECS: u64 = 60;

/// Whether `path` names a file Trunk hashed, and so one whose content can
/// never change under that URL.
///
/// Trunk hashes what it builds - the WASM bundle and the Tailwind sheet - but
/// `copy-file` / `copy-dir` assets keep their names (`echarts.min.js`, the
/// Font Awesome sheet, the locale files). An immutable TTL on those would pin
/// an old build until the cache expired, so only hashed files get one.
fn is_hashed_asset(path: &str) -> bool {
    let Some(name) = path.rsplit('/').next() else {
        return false;
    };
    let Some((stem, _ext)) = name.rsplit_once('.') else {
        return false;
    };
    // `<name>-<hash>`. Trunk emits 16 hex digits; requiring all 16 keeps a
    // date-stamped name like `app-20240101.js` out, which is a copy-file
    // asset whose content changes between releases under a stable name.
    let Some((_, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    hash.len() >= 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Add `Retry-After` to a 503.
///
/// A client that is told "unavailable" is owed a hint of when to come back.
/// Done here rather than at each 503 site because those return
/// `(StatusCode, Json<AitError>)`, which carries no headers - giving them all
/// a `Response` would mean reworking every handler signature for one field.
///
/// This is an approximation. One second describes our own gates, and an
/// upstream 503 arriving without a value of its own gets the same one, which
/// says nothing about the upstream's capacity. Telling the two apart means
/// knowing where the 503 came from, and that is precisely what a layer does
/// not know - the alternative was the signature change above. A relayed value
/// is always kept, so an upstream that states its own wins.
async fn retry_after_on_unavailable(req: Request, next: Next) -> Response {
    const RETRY_AFTER_SECS: u32 = 1;
    let mut resp = next.run(req).await;
    if resp.status() == StatusCode::SERVICE_UNAVAILABLE
        && !resp.headers().contains_key(header::RETRY_AFTER)
    {
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&RETRY_AFTER_SECS.to_string())
                .expect("a small integer is a valid header value"),
        );
    }
    resp
}

/// Paths serving JSON or SSE rather than the built bundle.
fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/") || path == "/v1" || path.starts_with("/v1/")
}

/// `Cache-Control` for the built bundle.
///
/// `index.html` names the hashed assets, so it must always be revalidated: a
/// stale copy keeps a client on the previous deploy. Everything else the
/// fallback serves that is not a hashed asset gets the same treatment, since
/// those names are stable across versions.
async fn bundle_cache_control(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let immutable = !is_api_path(&path) && is_hashed_asset(&path);
    let mut resp = next.run(req).await;
    // The streamed proxy path sets `no-cache` itself; leave an existing value
    // alone rather than second-guessing the handler that chose it.
    if resp.headers().contains_key(header::CACHE_CONTROL) {
        return resp;
    }
    // Only successful responses: a 404 rendered through the SPA fallback must
    // not be cached as immutable.
    let value = if immutable && resp.status().is_success() {
        HeaderValue::from_static("public, max-age=31536000, immutable")
    } else if is_api_path(&path) {
        // Completions and log pages carry user content; a shared cache must
        // not keep a copy even briefly.
        HeaderValue::from_static("no-store")
    } else {
        HeaderValue::from_static("no-cache")
    };
    resp.headers_mut().insert(header::CACHE_CONTROL, value);
    resp
}

/// Relative path of the built frontend bundle inside a deployment root.
const FRONTEND_DIST: &str = "frontend/dist";

/// Root of the built frontend bundle.
///
/// Prefers the directory beside the executable (the deployed layout) and falls
/// back to a CWD-relative path for `cargo run`, so serving the UI no longer
/// depends on being started from the workspace root. A candidate is only used
/// when it actually contains `index.html`.
fn frontend_dist_dir() -> PathBuf {
    let candidates = [
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(FRONTEND_DIST))),
        Some(PathBuf::from(FRONTEND_DIST)),
    ];
    candidates
        .iter()
        .flatten()
        .find(|dir| dir.join("index.html").is_file())
        .cloned()
        .unwrap_or_else(|| PathBuf::from(FRONTEND_DIST))
}

fn build_app(state: app::AppState) -> Router {
    // Admin API routes. Web-admin authentication is delegated to a reverse
    // proxy (e.g. nginx + Authelia); Ait does not authenticate these routes.
    let admin_api = Router::new()
        // Provider management
        .route("/providers", post(create_provider))
        .route("/providers", get(list_providers))
        .route("/providers/{id}", get(get_provider))
        .route("/providers/{id}", put(update_provider))
        .route("/providers/{id}", delete(delete_provider))
        .route("/provider-types", get(list_provider_types))
        // Model management
        .route("/models", post(create_model))
        .route("/models", get(list_models))
        .route("/models/{name}", get(get_model))
        .route("/models/{name}", put(update_model))
        .route("/models/{name}", delete(delete_model))
        // API key management (global)
        .route("/api-keys", get(list_api_keys))
        .route("/api-keys", post(create_api_key))
        .route("/api-keys/{key}", put(update_api_key))
        .route("/api-keys/{key}", delete(delete_api_key))
        // Overview statistics
        .route("/stats", get(overview_stats))
        // Analytics
        .route("/data/requests", get(requests))
        .route("/data/tokens", get(tokens))
        .route("/data/model-dist", get(model_dist))
        .route("/data/token-dist", get(token_dist))
        // Proxy logs
        .route("/data/proxy-log", get(list_proxy_logs))
        .fallback(|| async { not_found("404 not found") })
        .layer(DefaultBodyLimit::max(ADMIN_MAX_BODY_BYTES))
        // Inside access_log so a timed-out request is still audited, and
        // outside it in effect only for the handler: nothing in the admin API
        // should take anywhere near this, but a stuck one must not hold its
        // connection open indefinitely.
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(ADMIN_TIMEOUT_SECS),
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            access_log_middleware,
        ))
        // Admin JSON responses only; /v1 is excluded so SSE streams and
        // upstream-encoded bodies are never re-compressed.
        .layer(CompressionLayer::new());

    // Health check (no auth required)
    let health_route = Router::new().route("/health", get(health));

    // OpenAI-compatible proxy routes — nested under /v1 so unmatched paths return 404
    let proxy_api_v1 = Router::new()
        .route("/chat/completions", post(chat_completions))
        .route("/completions", post(completions))
        .route("/embeddings", post(embeddings))
        .route("/responses", post(responses))
        .route("/models", get(list_models_proxy))
        .fallback(|| async { not_found("404 not found") })
        // Innermost-first: the body limit rejects oversized bodies before the
        // handler parses them, access_log wraps auth so that rejected
        // requests still appear in the audit trail, and the limit sits inside
        // access_log so a 413 is audited (same as the admin API).
        .layer(if state.config.proxy.max_request_body_bytes == 0 {
            DefaultBodyLimit::disable()
        } else {
            DefaultBodyLimit::max(state.config.proxy.max_request_body_bytes as usize)
        })
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            access_log_middleware,
        ));

    // Serve frontend static files
    let dist = frontend_dist_dir();
    let frontend_root = ServeDir::new(&dist);
    let frontend_spa = frontend_root
        .clone()
        .fallback(ServeFile::new(dist.join("index.html")));

    let trace_level = parse_level(&state.config.log.tower_http_trace);
    let cors = cors_layer(
        &state.config.security.cors_allowed_origins,
        state.config.security.cors_allow_credentials,
    );

    Router::new()
        .nest_service("/static", frontend_root)
        .fallback_service(frontend_spa)
        .nest("/v1", proxy_api_v1)
        .merge(health_route)
        .nest("/api", Router::new().merge(admin_api))
        .with_state(state)
        // Innermost so it sees the final response: CORS and tracing sit above
        // it and do not care about this header.
        .layer(axum::middleware::from_fn(bundle_cache_control))
        .layer(axum::middleware::from_fn(retry_after_on_unavailable))
        .layer(cors)
        .layer(TraceLayer::new_for_http().on_response(DefaultOnResponse::new().level(trace_level)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_config_path_no_flag_returns_none() {
        assert_eq!(parse_config_path_from(args(&["ait"]).into_iter()), None);
        assert_eq!(
            parse_config_path_from(args(&["ait", "-x", "foo"]).into_iter()),
            None
        );
    }

    #[test]
    fn parse_config_path_short_flag_returns_value() {
        assert_eq!(
            parse_config_path_from(args(&["ait", "-c", "config/test"]).into_iter()),
            Some("config/test".to_string())
        );
    }

    #[test]
    fn parse_config_path_long_flag_returns_value() {
        assert_eq!(
            parse_config_path_from(args(&["ait", "--config", "config/prod"]).into_iter()),
            Some("config/prod".to_string())
        );
    }

    #[test]
    fn admin_timeout_clears_the_steps_under_it() {
        // A request can legitimately spend the gate wait and then a full
        // blocking call, so the ceiling has to outlast both. Set below that
        // and healthy admin requests start answering 408 - which is the
        // regression worth pinning, since waiting 60s to observe an actual
        // timeout is not something a unit test should do.
        assert!(
            Duration::from_secs(ADMIN_TIMEOUT_SECS)
                > crate::app::GATE_ACQUIRE_TIMEOUT + crate::blocking::BLOCKING_TIMEOUT,
            "the admin ceiling must outlast the steps it is meant to bound"
        );
    }

    #[test]
    fn is_hashed_asset_only_matches_trunk_output() {
        // Trunk hashes the bundle and the Tailwind sheet...
        assert!(is_hashed_asset("/ait-frontend-3f2a1b0c9d8e7f60.js"));
        assert!(is_hashed_asset("/ait_frontend_bg-3f2a1b0c9d8e7f60.wasm"));
        // ...but not copy-file / copy-dir assets, whose names are stable
        // across versions, nor the entry document.
        assert!(!is_hashed_asset("/echarts.min.js"));
        assert!(!is_hashed_asset(
            "/fontawesome-free-7.3.0-web/css/all.min.css"
        ));
        // A date stamp is eight hex-looking digits, which is why the
        // threshold is 16: this is a copy-file asset whose content changes
        // between releases under a stable name.
        assert!(!is_hashed_asset("/vendor/app-20240101.js"));
        assert!(!is_hashed_asset("/index.html"));
        assert!(!is_hashed_asset("/"));
    }

    #[test]
    fn parse_level_maps_all_levels() {
        assert_eq!(parse_level("trace"), tracing::Level::TRACE);
        assert_eq!(parse_level("debug"), tracing::Level::DEBUG);
        assert_eq!(parse_level("info"), tracing::Level::INFO);
        assert_eq!(parse_level("warn"), tracing::Level::WARN);
        assert_eq!(parse_level("error"), tracing::Level::ERROR);
        assert_eq!(parse_level("INFO"), tracing::Level::INFO);
        // Unknown values fall back to INFO.
        assert_eq!(parse_level("verbose"), tracing::Level::INFO);
    }

    #[test]
    fn frontend_dist_dir_resolves_to_frontend_dist() {
        // Both resolutions (beside the executable or CWD relative) must end
        // with the same path components.
        let dir = frontend_dist_dir();
        assert!(dir.ends_with(FRONTEND_DIST), "unexpected dir: {dir:?}");
    }

    fn cors_router(cors: CorsLayer) -> Router {
        Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .layer(cors)
    }

    async fn get_with_origin(router: &Router, origin: &str) -> Option<String> {
        let request = Request::builder()
            .method(Method::GET)
            .uri("/")
            .header(header::ORIGIN, origin)
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        response
            .headers()
            .get(ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    }

    #[tokio::test]
    async fn cors_layer_empty_origins_sends_no_header() {
        let router = cors_router(cors_layer(&[], false));
        assert!(
            get_with_origin(&router, "https://evil.example.com")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn cors_layer_wildcard_without_credentials_is_permissive() {
        let router = cors_router(cors_layer(&["*".to_string()], false));
        assert_eq!(
            get_with_origin(&router, "https://evil.example.com")
                .await
                .as_deref(),
            Some("*")
        );
    }

    #[tokio::test]
    async fn cors_layer_wildcard_never_mirrors_origin() {
        // `*` must stay a literal `*` and must never carry credentials even if
        // the flag is passed: config load rejects that combination.
        let router = cors_router(cors_layer(&["*".to_string()], true));
        assert_eq!(
            get_with_origin(&router, "https://app.example.com")
                .await
                .as_deref(),
            Some("*")
        );
        assert!(
            get_with_origin(&router, "https://app.example.com")
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn cors_layer_specific_origins_allow_only_listed() {
        let router = cors_router(cors_layer(&["https://app.example.com".to_string()], false));
        assert_eq!(
            get_with_origin(&router, "https://app.example.com")
                .await
                .as_deref(),
            Some("https://app.example.com")
        );
        assert!(
            get_with_origin(&router, "https://other.example.com")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn stale_static_asset_returns_404() {
        // A hash-named asset from an old deployment must 404 cleanly, not fall
        // back to index.html: a 200 + text/html response would surface in the
        // browser as a MIME error instead of a missing file.
        let (state, _dir) = crate::test_utils::create_test_state();
        let router = build_app(state);
        let request = Request::builder()
            .method(Method::GET)
            .uri("/static/no-such-hash.js")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn index_html_is_never_served_as_immutable() {
        // The entry document names the hashed assets, so caching it pins a
        // client to the deploy it first loaded. This is the property the
        // bundle cache-control layer exists for.
        let (state, _dir) = crate::test_utils::create_test_state();
        let router = build_app(state);
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
    }

    #[tokio::test]
    async fn retry_after_is_added_to_an_unavailable_response() {
        let router = Router::new()
            .route("/x", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
            .layer(axum::middleware::from_fn(retry_after_on_unavailable));
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/x")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "1");
    }

    #[tokio::test]
    async fn retry_after_relayed_from_upstream_is_kept() {
        // The proxy forwards `retry-after`; that value describes the upstream,
        // so ours must not replace it.
        let router = Router::new()
            .route(
                "/x",
                get(|| async {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::RETRY_AFTER, HeaderValue::from_static("30"))],
                    )
                }),
            )
            .layer(axum::middleware::from_fn(retry_after_on_unavailable));
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/x")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "30");
    }

    #[tokio::test]
    async fn admin_api_accessible_without_auth() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let router = build_app(state);
        let request = Request::builder()
            .method(Method::GET)
            .uri("/api/providers")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn proxy_api_rejects_without_api_key() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let router = build_app(state);
        let request = Request::builder()
            .method(Method::GET)
            .uri("/v1/models")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn api_fallbacks_are_covered_by_the_access_log() {
        // A fallback registered after the layers is not wrapped by them, so
        // unmatched paths used to bypass access logging entirely - and `/v1`
        // ones bypassed auth as well.
        for (uri, expected) in [
            ("/api/nope", StatusCode::NOT_FOUND),
            // Unmatched `/v1` paths now reach auth, so an unauthenticated
            // caller is told it has no key rather than that the path is
            // unknown.
            ("/v1/nope", StatusCode::UNAUTHORIZED),
        ] {
            let (state, _dir) = crate::test_utils::create_test_state();
            let router = build_app(state);
            let response = router
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{uri}");
            assert!(
                response.headers().contains_key("x-request-id"),
                "{uri} must go through access_log_middleware"
            );
        }
    }

    #[tokio::test]
    async fn proxy_api_accepts_valid_api_key() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let (_stored, raw_key) = state.db.insert_api_key("test-key", None).unwrap();
        let router = build_app(state);
        let request = Request::builder()
            .method(Method::GET)
            .uri("/v1/models")
            .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
