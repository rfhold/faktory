//! Same-origin Axum, Tonic gRPC-web, artifact, health, and MCP composition.

use std::{
    convert::Infallible,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::{MatchedPath, Path, State},
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse as _, Response},
    routing::{get, get_service},
};
use faktory_proto::v1::faktory_service_server::FaktoryServiceServer;
use opentelemetry::{KeyValue, global};
use tonic::service::Routes;
use tower::{Layer, Service, ServiceBuilder};
use tower_http::{
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use waltr_server::access_auth::{
    GrpcAccessAuthLayer, GrpcTransportLayer, access_auth_router, require_browser_session,
};

use crate::{
    auth::AuthConfig,
    mcp::FaktoryMcp,
    model::{Repository, RepositoryError},
    production::ProductionAuthRuntime,
    render::{RenderConfig, RenderQueue, StlCoordinator, StlError},
    service::FaktoryGrpcService,
    storage::ObjectStore,
    visual::{HttpVisualRenderer, UnavailableVisualRenderer, VisualCoordinator, VisualRenderer},
};

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub auth: AuthConfig,
    pub public_base_url: String,
    pub companion_origin: Option<String>,
    pub static_directory: Option<PathBuf>,
    pub render: RenderConfig,
    pub visual: VisualRendererConfig,
    pub watch_capacity: usize,
}

#[derive(Clone)]
pub enum VisualRendererConfig {
    Disabled,
    Http { base_url: String, timeout: Duration },
}

impl std::fmt::Debug for VisualRendererConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => formatter.write_str("Disabled"),
            Self::Http { timeout, .. } => formatter
                .debug_struct("Http")
                .field("timeout", timeout)
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Clone, Debug)]
struct AppState {
    repository: Repository,
    stl: StlCoordinator,
    readiness: AuthReadiness,
}

#[derive(Clone, Debug)]
enum AuthReadiness {
    Disabled,
    Production(Arc<ProductionAuthRuntime>),
}

#[derive(Clone, Debug)]
pub struct Runtime {
    router: Router,
    repository: Repository,
    renders: RenderQueue,
}

#[derive(Clone)]
struct HttpMetrics {
    requests: opentelemetry::metrics::Counter<u64>,
    active_requests: opentelemetry::metrics::UpDownCounter<i64>,
    duration: opentelemetry::metrics::Histogram<f64>,
    #[cfg(test)]
    active_balance: Arc<std::sync::atomic::AtomicI64>,
    #[cfg(test)]
    completed_requests: Arc<std::sync::atomic::AtomicU64>,
}

impl HttpMetrics {
    fn new() -> Self {
        Self::from_meter(global::meter("faktory.http"))
    }

    fn from_meter(meter: opentelemetry::metrics::Meter) -> Self {
        Self {
            requests: meter
                .u64_counter("http.server.request.count")
                .with_description("Completed HTTP server requests")
                .build(),
            active_requests: meter
                .i64_up_down_counter("http.server.active_requests")
                .with_description("Active HTTP server requests")
                .build(),
            duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_description("HTTP server request duration")
                .build(),
            #[cfg(test)]
            active_balance: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            #[cfg(test)]
            completed_requests: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    fn add_active(&self, value: i64, attributes: &[KeyValue]) {
        self.active_requests.add(value, attributes);
        #[cfg(test)]
        self.active_balance
            .fetch_add(value, std::sync::atomic::Ordering::Relaxed);
    }
}

struct RequestMetricsGuard {
    metrics: HttpMetrics,
    span: tracing::Span,
    method: String,
    route: String,
    started: Instant,
    finished: bool,
}

impl RequestMetricsGuard {
    fn new(metrics: HttpMetrics, span: tracing::Span, method: String, route: String) -> Self {
        metrics.add_active(
            1,
            &[
                KeyValue::new("http.request.method", method.clone()),
                KeyValue::new("http.route", route.clone()),
            ],
        );
        Self {
            metrics,
            span,
            method,
            route,
            started: Instant::now(),
            finished: false,
        }
    }

    fn complete(&mut self, status: StatusCode) {
        let outcome = if status.is_server_error() {
            "error"
        } else {
            "success"
        };
        self.finish(Some(status), outcome);
    }

    fn finish(&mut self, status: Option<StatusCode>, outcome: &'static str) {
        if self.finished {
            return;
        }
        self.finished = true;
        let elapsed = self.started.elapsed().as_secs_f64();
        self.span.record("http.outcome", outcome);
        if let Some(status) = status {
            self.span
                .record("http.response.status_code", status.as_u16());
            if status.is_server_error() {
                self.span.record("otel.status_code", "ERROR");
            }
        } else {
            self.span.record("otel.status_code", "ERROR");
        }

        let active_attributes = [
            KeyValue::new("http.request.method", self.method.clone()),
            KeyValue::new("http.route", self.route.clone()),
        ];
        let mut completed_attributes = vec![
            KeyValue::new("http.request.method", self.method.clone()),
            KeyValue::new("http.route", self.route.clone()),
            KeyValue::new("http.outcome", outcome),
        ];
        if let Some(status) = status {
            completed_attributes.push(KeyValue::new(
                "http.response.status_code",
                i64::from(status.as_u16()),
            ));
        }
        self.metrics.add_active(-1, &active_attributes);
        self.metrics.requests.add(1, &completed_attributes);
        #[cfg(test)]
        self.metrics
            .completed_requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.metrics.duration.record(elapsed, &completed_attributes);
        let _entered = self.span.enter();
        if let Some(status) = status {
            tracing::info!(
                http.request.method = self.method,
                http.route = self.route,
                http.response.status_code = status.as_u16(),
                http.outcome = outcome,
                duration_seconds = elapsed,
                "http request completed"
            );
        } else {
            tracing::info!(
                http.request.method = self.method,
                http.route = self.route,
                http.outcome = outcome,
                duration_seconds = elapsed,
                "http request completed"
            );
        }
    }
}

impl Drop for RequestMetricsGuard {
    fn drop(&mut self) {
        self.finish(None, "cancelled");
    }
}

impl Runtime {
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    #[must_use]
    pub const fn repository(&self) -> &Repository {
        &self.repository
    }

    #[must_use]
    pub const fn render_queue(&self) -> &RenderQueue {
        &self.renders
    }
}

pub async fn build_runtime(
    store: Arc<dyn ObjectStore>,
    config: AppConfig,
) -> Result<Runtime, String> {
    let visual: Arc<dyn VisualRenderer> = match &config.visual {
        VisualRendererConfig::Disabled => {
            if matches!(config.auth, AuthConfig::Production(_)) {
                return Err("visual renderer is required in production".to_owned());
            }
            Arc::new(UnavailableVisualRenderer)
        }
        VisualRendererConfig::Http { base_url, timeout } => Arc::new(
            HttpVisualRenderer::new(base_url, *timeout)
                .map_err(|_| "invalid visual renderer configuration".to_owned())?,
        ),
    };
    let wait_timeout = match &config.visual {
        VisualRendererConfig::Disabled => Duration::from_secs(1),
        VisualRendererConfig::Http { timeout, .. } => *timeout,
    };
    build_runtime_with_visual_renderer(store, config, visual, wait_timeout).await
}

pub async fn build_runtime_with_visual_renderer(
    store: Arc<dyn ObjectStore>,
    config: AppConfig,
    visual_renderer: Arc<dyn VisualRenderer>,
    visual_timeout: Duration,
) -> Result<Runtime, String> {
    validate_companion_origin(
        config.companion_origin.as_deref(),
        &config.public_base_url,
        matches!(config.auth, AuthConfig::Disabled),
    )?;
    crate::migrations::run(store.clone())
        .await
        .map_err(startup_migration_error)?;
    let repository = Repository::new(store, config.watch_capacity);
    repository
        .reconcile_model_release_rollout_intents()
        .await
        .inspect_err(|error| {
            tracing::error!(
                repository.error.kind = error.kind(),
                "startup model release rollout intent reconciliation failed"
            );
        })
        .map_err(|_| "startup model release rollout intent reconciliation failed".to_owned())?;
    repository
        .resume_incomplete_model_release_rollouts()
        .await
        .map_err(startup_rollout_recovery_error)?;
    let visual = VisualCoordinator::new(visual_renderer, visual_timeout);
    let renders = RenderQueue::start_with_visual(repository.clone(), config.render.clone(), visual)
        .map_err(|_| "invalid render configuration".to_owned())?;
    renders
        .reconcile(&repository)
        .await
        .map_err(startup_reconciliation_error)?;

    let router = match &config.auth {
        AuthConfig::Disabled => {
            build_disabled_router(&config, repository.clone(), renders.clone())?
        }
        AuthConfig::Production(production_config) => {
            if production_config.public_base_url.trim_end_matches('/')
                != config.public_base_url.trim_end_matches('/')
            {
                return Err("production public base URLs must match".to_owned());
            }
            let production = Arc::new(ProductionAuthRuntime::initialize(production_config).await?);
            build_production_router(&config, repository.clone(), renders.clone(), production)?
        }
    };

    Ok(Runtime {
        router,
        repository,
        renders,
    })
}

fn startup_reconciliation_error(error: RepositoryError) -> String {
    tracing::error!(
        repository.error.kind = error.kind(),
        "startup reconciliation failed"
    );
    "startup reconciliation failed".to_owned()
}

fn startup_rollout_recovery_error(error: RepositoryError) -> String {
    tracing::error!(
        repository.error.kind = error.kind(),
        "startup model release rollout recovery failed"
    );
    "startup model release rollout recovery failed".to_owned()
}

fn startup_migration_error(error: RepositoryError) -> String {
    tracing::error!(
        repository.error.kind = error.kind(),
        "startup object-store migration failed"
    );
    "startup object-store migration failed".to_owned()
}

fn build_disabled_router(
    config: &AppConfig,
    repository: Repository,
    renders: RenderQueue,
) -> Result<Router, String> {
    let mut grpc_routes = Routes::builder();
    grpc_routes.add_service(FaktoryServiceServer::new(FaktoryGrpcService::new(
        repository.clone(),
    )));
    let grpc = ServiceBuilder::new()
        .layer(tonic_web::GrpcWebLayer::new())
        .service(grpc_routes.routes());
    let stl = StlCoordinator::new(repository.clone(), config.render.clone(), &renders);
    let mcp = FaktoryMcp::new(repository.clone(), renders, &config.public_base_url)?;
    let prints = mcp.print_router(stl.clone());
    let mcp = mcp.router();
    let state = AppState {
        stl,
        repository,
        readiness: AuthReadiness::Disabled,
    };
    let artifact_routes = artifact_router(state.clone());
    let router = base_router(state)
        .merge(prints)
        .merge(artifact_routes)
        .merge(runtime_config_router(config))
        .merge(mcp);
    let mut router = router;
    if let Some(directory) = &config.static_directory {
        router = router
            .route(
                "/",
                get_service(
                    ServeDir::new(directory.clone()).append_index_html_on_directories(true),
                )
                .fallback_service(grpc.clone()),
            )
            .route(
                "/{*path}",
                get_service(
                    ServeDir::new(directory.clone())
                        .append_index_html_on_directories(true)
                        .fallback(ServeFile::new(directory.join("index.html"))),
                )
                .fallback_service(grpc.clone()),
            );
    }
    Ok(with_http_telemetry(router.fallback_service(grpc)))
}

fn build_production_router(
    config: &AppConfig,
    repository: Repository,
    renders: RenderQueue,
    production: Arc<ProductionAuthRuntime>,
) -> Result<Router, String> {
    let mut grpc_routes = Routes::builder();
    grpc_routes.add_service(FaktoryServiceServer::new(FaktoryGrpcService::new(
        repository.clone(),
    )));
    let grpc = ServiceBuilder::new()
        .layer(GrpcWebOnlyLayer)
        .layer(GrpcTransportLayer)
        .layer(tonic_web::GrpcWebLayer::new())
        .layer(GrpcAccessAuthLayer::new(production.browser.clone()))
        .service(grpc_routes.routes());
    let browser_auth =
        middleware::from_fn_with_state(production.browser.clone(), require_browser_session);
    let production_config = match &config.auth {
        AuthConfig::Production(config) => config,
        AuthConfig::Disabled => unreachable!("production router mode"),
    };
    let stl = StlCoordinator::new(repository.clone(), config.render.clone(), &renders);
    let mcp = FaktoryMcp::new(repository.clone(), renders, &config.public_base_url)?;
    let prints = mcp.print_router(stl.clone());
    let mcp = mcp.hosted_router(
        production_config.mcp_resource(),
        production_config.oauth_issuer(),
        production.oauth.clone(),
    )?;
    let state = AppState {
        stl,
        repository,
        readiness: AuthReadiness::Production(production.clone()),
    };
    let artifact_routes = artifact_router(state.clone()).layer(browser_auth.clone());
    let router = base_router(state)
        .merge(prints)
        .merge(artifact_routes)
        .merge(runtime_config_router(config).layer(browser_auth.clone()))
        .merge(access_auth_router(production.browser.clone()))
        .merge(production.oauth.router())
        .merge(production.oidc_owner.router())
        .merge(mcp);
    let mut router = router;
    if let Some(directory) = &config.static_directory {
        router = router
            .route(
                "/",
                get_service(
                    ServeDir::new(directory.clone()).append_index_html_on_directories(true),
                )
                .layer(browser_auth.clone())
                .fallback_service(grpc.clone()),
            )
            .route(
                "/{*path}",
                get_service(
                    ServeDir::new(directory.clone())
                        .append_index_html_on_directories(true)
                        .fallback(ServeFile::new(directory.join("index.html"))),
                )
                .layer(browser_auth)
                .fallback_service(grpc.clone()),
            );
    }
    Ok(with_http_telemetry(router.fallback_service(grpc)))
}

fn validate_companion_origin(
    origin: Option<&str>,
    public_base_url: &str,
    auth_disabled: bool,
) -> Result<(), String> {
    let Some(origin) = origin else {
        return Ok(());
    };
    let invalid = || "invalid companion origin configuration".to_owned();
    let url = url::Url::parse(origin).map_err(|_| invalid())?;
    let public = url::Url::parse(public_base_url).map_err(|_| invalid())?;
    let local = match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => {
            ip.is_loopback() || (auth_disabled && (ip.is_private() || ip.is_link_local()))
        }
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback()
                || (auth_disabled && (ip.is_unique_local() || ip.is_unicast_link_local()))
        }
        _ => false,
    };
    if !matches!(url.scheme(), "https" | "http")
        || (url.scheme() == "http" && !local)
        || url.origin().ascii_serialization() != origin
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(public.scheme(), "https" | "http")
        || !public.username().is_empty()
        || public.password().is_some()
        || public.path() != "/"
        || public.query().is_some()
        || public.fragment().is_some()
        || public.origin() == url.origin()
    {
        return Err(invalid());
    }
    Ok(())
}

fn runtime_config_router(config: &AppConfig) -> Router {
    let origin = config.companion_origin.clone();
    Router::new().route(
        "/runtime-config",
        get(move || {
            let origin = origin.clone();
            async move {
                let mut response =
                    axum::Json(serde_json::json!({"companion_origin": origin})).into_response();
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store"),
                );
                response.headers_mut().insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                response
            }
        }),
    )
}

fn artifact_router(state: AppState) -> Router {
    let artifact_state = state.clone();
    let output_artifact_state = state.clone();
    let preview_state = state.clone();
    let output_preview_state = state;
    let stl_state = output_preview_state.clone();
    let companion_state = stl_state.clone();
    Router::new()
        .route(
            "/artifacts/{model_id}/{revision}/companion",
            get(move |path| companion(State(companion_state.clone()), path)),
        )
        .route(
            "/artifacts/{model_id}/{revision}/model.glb",
            get(move |path, headers| geometry(State(artifact_state.clone()), path, headers)),
        )
        .route(
            "/artifacts/{model_id}/{revision}/preview.svg",
            get(move |path, headers| preview(State(preview_state.clone()), path, headers)),
        )
        .route(
            "/artifacts/{model_id}/{revision}/outputs/{output_id}/model.glb",
            get(move |path, headers| {
                output_geometry(State(output_artifact_state.clone()), path, headers)
            }),
        )
        .route(
            "/artifacts/{model_id}/{revision}/outputs/{output_id}/preview.svg",
            get(move |path, headers| {
                output_preview(State(output_preview_state.clone()), path, headers)
            }),
        )
        .route(
            "/artifacts/{model_id}/{revision}/outputs/{output_id}/model.stl",
            get(move |path, headers| output_stl(State(stl_state.clone()), path, headers)),
        )
}

fn with_http_telemetry(router: Router) -> Router {
    let metrics = HttpMetrics::new();
    router
        .layer(TraceLayer::new_for_http().make_span_with(
            |request: &Request<Body>| tracing::debug_span!("request", method = %request.method()),
        ))
        .layer(middleware::from_fn(move |request, next| {
            instrument_request(request, next, metrics.clone())
        }))
}

async fn instrument_request(request: Request<Body>, next: Next, metrics: HttpMetrics) -> Response {
    if matches!(request.uri().path(), "/health" | "/ready") {
        return next.run(request).await;
    }

    let method = bounded_http_method(request.method()).to_owned();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(
            || stable_path_class(request.uri().path()),
            MatchedPath::as_str,
        )
        .to_owned();
    let parent = global::get_text_map_propagator(|propagator| {
        propagator.extract(&HeaderExtractor(request.headers()))
    });
    let span = tracing::info_span!(
        "http.server.request",
        http.request.method = %method,
        http.route = %route,
        http.response.status_code = tracing::field::Empty,
        http.outcome = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
    );
    let _ = span.set_parent(parent);
    let mut metrics_guard = RequestMetricsGuard::new(metrics, span.clone(), method, route);
    let response = next.run(request).instrument(span.clone()).await;
    metrics_guard.complete(response.status());
    response
}

const fn bounded_http_method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        _ => "OTHER",
    }
}

fn stable_path_class(path: &str) -> &'static str {
    match path {
        "/mcp" => "/mcp",
        _ if path.starts_with("/.well-known/") => "/.well-known/*",
        _ if path.starts_with("/auth/") => "/auth/*",
        _ if path.starts_with("/oauth/") => "/oauth/*",
        _ if path.starts_with("/oidc/") => "/oidc/*",
        _ if path.starts_with("/faktory.v1.FaktoryService/") => "/faktory.v1.FaktoryService/*",
        _ => "unmatched",
    }
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl opentelemetry::propagation::Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(axum::http::HeaderName::as_str).collect()
    }
}

#[derive(Clone, Copy, Debug)]
struct GrpcWebOnlyLayer;

impl<S> Layer<S> for GrpcWebOnlyLayer {
    type Service = GrpcWebOnlyService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        GrpcWebOnlyService { inner }
    }
}

#[derive(Clone, Debug)]
struct GrpcWebOnlyService<S> {
    inner: S,
}

impl<S> Service<http::Request<Body>> for GrpcWebOnlyService<S>
where
    S: Service<
            http::Request<Body>,
            Response = http::Response<tonic::body::Body>,
            Error = Infallible,
        > + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        if !is_grpc_web(request.headers()) {
            return Box::pin(async {
                Ok(tonic::Status::unauthenticated("gRPC-web browser session required").into_http())
            });
        }
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move { inner.call(request).await })
    }
}

fn is_grpc_web(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            matches!(
                value,
                "application/grpc-web"
                    | "application/grpc-web+proto"
                    | "application/grpc-web-text"
                    | "application/grpc-web-text+proto"
            )
        })
}

fn base_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(move || ready(State(state.clone()))))
}

async fn health() -> impl axum::response::IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        "{\"status\":\"healthy\"}",
    )
}

async fn ready(State(state): State<AppState>) -> Response {
    let auth_ready = match state.readiness {
        AuthReadiness::Disabled => true,
        AuthReadiness::Production(auth) => auth.ready().await,
    };
    if auth_ready && state.repository.ready().await.is_ok() {
        StatusCode::OK.into_response()
    } else {
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    }
}

async fn geometry(
    State(state): State<AppState>,
    Path((model_id, revision)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let output_id = match current_primary_output_id(&state.repository, &model_id, &revision).await {
        Ok(output_id) => output_id,
        Err(response) => return response,
    };
    geometry_response(state, model_id, revision, output_id, headers).await
}

async fn companion(
    State(state): State<AppState>,
    Path((model_id, revision)): Path<(String, String)>,
) -> Response {
    let mut response = match state.repository.companion(&model_id, &revision).await {
        Ok(Ok(Some(payload))) => axum::Json(payload).into_response(),
        Ok(Ok(None)) | Err(RepositoryError::Invalid | RepositoryError::NotFound) => (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error": "companion not found"})),
        )
            .into_response(),
        Ok(Err(_)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(
                serde_json::json!({"error": "companion contains unsupported or invalid content"}),
            ),
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": "companion unavailable"})),
        )
            .into_response(),
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn output_geometry(
    State(state): State<AppState>,
    Path((model_id, revision, output_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    geometry_response(state, model_id, revision, output_id, headers).await
}

async fn output_stl(
    State(state): State<AppState>,
    Path((model_id, revision, output_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let bytes = match state
        .stl
        .get(model_id.clone(), revision.clone(), output_id.clone())
        .await
    {
        Ok(bytes) => bytes,
        Err(StlError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(StlError::InvalidGeometry) => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
        Err(StlError::Timeout) => return StatusCode::GATEWAY_TIMEOUT.into_response(),
        Err(StlError::Unavailable) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let etag = format!("\"stl-v1:{revision}:{output_id}\"");
    let not_modified = if_none_match(&headers, &etag);
    let length = if not_modified { 0 } else { bytes.len() };
    let mut response = Response::new(if not_modified {
        Body::empty()
    } else {
        Body::from(bytes)
    });
    *response.status_mut() = if not_modified {
        StatusCode::NOT_MODIFIED
    } else {
        StatusCode::OK
    };
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("model/stl"));
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename=\"{model_id}-{output_id}.stl\""
        ))
        .expect("validated model and output IDs"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&etag).expect("validated revision and output ID"),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn geometry_response(
    state: AppState,
    model_id: String,
    revision: String,
    output_id: String,
    headers: HeaderMap,
) -> Response {
    let bytes = match state
        .repository
        .geometry_output(&model_id, &revision, &output_id)
        .await
    {
        Ok(geometry) => geometry,
        Err(RepositoryError::Invalid | RepositoryError::NotFound) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let etag = format!("\"{revision}:{output_id}\"");
    if if_none_match(&headers, &etag) {
        return response_with_headers(StatusCode::NOT_MODIFIED, Body::empty(), &etag, None, 0);
    }
    let length = bytes.len();
    if let Some(range) = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
    {
        let Some((start, end)) = parse_range(range, length) else {
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{length}")).expect("valid content range"),
            );
            return response;
        };
        let body = Body::from(bytes.slice(start..=end));
        return response_with_headers(
            StatusCode::PARTIAL_CONTENT,
            body,
            &etag,
            Some((start, end, length)),
            end - start + 1,
        );
    }
    response_with_headers(StatusCode::OK, Body::from(bytes), &etag, None, length)
}

async fn preview(
    State(state): State<AppState>,
    Path((model_id, revision)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let output_id = match current_primary_output_id(&state.repository, &model_id, &revision).await {
        Ok(output_id) => output_id,
        Err(response) => return response,
    };
    preview_response(state, model_id, revision, output_id, headers).await
}

async fn output_preview(
    State(state): State<AppState>,
    Path((model_id, revision, output_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    preview_response(state, model_id, revision, output_id, headers).await
}

async fn preview_response(
    state: AppState,
    model_id: String,
    revision: String,
    output_id: String,
    headers: HeaderMap,
) -> Response {
    let bytes = match state
        .repository
        .preview_output(&model_id, &revision, &output_id)
        .await
    {
        Ok(preview) => preview,
        Err(RepositoryError::Invalid | RepositoryError::NotFound) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let etag = format!("\"{revision}:{output_id}\"");
    let not_modified = if_none_match(&headers, &etag);
    let (status, body, content_length) = if not_modified {
        (StatusCode::NOT_MODIFIED, Body::empty(), 0)
    } else {
        let length = bytes.len();
        (StatusCode::OK, Body::from(bytes), length)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml"),
    );
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response_headers.insert(
        header::ETAG,
        HeaderValue::from_str(&etag).expect("revision etag is valid"),
    );
    response_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(content_length));
    response_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
    );
    response
}

async fn current_primary_output_id(
    repository: &Repository,
    model_id: &str,
    revision: &str,
) -> Result<String, Response> {
    let model = repository
        .get_model(model_id)
        .await
        .map_err(repository_response)?;
    if model.record.current_successful_source_revision != revision {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    model
        .record
        .primary_output()
        .map(|output| output.output_id)
        .map_err(repository_response)
}

fn repository_response(error: RepositoryError) -> Response {
    match error {
        RepositoryError::Invalid | RepositoryError::NotFound => {
            StatusCode::NOT_FOUND.into_response()
        }
        _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn if_none_match(headers: &HeaderMap, current_etag: &str) -> bool {
    headers.get_all(header::IF_NONE_MATCH).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*"
                    || candidate.strip_prefix("W/").unwrap_or(candidate) == current_etag
            })
        })
    })
}

fn response_with_headers(
    status: StatusCode,
    body: Body,
    etag: &str,
    range: Option<(usize, usize, usize)>,
    content_length: usize,
) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("model/gltf-binary"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(etag).expect("revision etag is valid"),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(content_length));
    if let Some((start, end, total)) = range {
        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
                .expect("valid content range"),
        );
    }
    response
}

fn parse_range(value: &str, length: usize) -> Option<(usize, usize)> {
    let value = value.strip_prefix("bytes=")?;
    if value.contains(',') || length == 0 {
        return None;
    }
    let (start, end) = value.split_once('-')?;
    if start.is_empty() {
        let suffix = end.parse::<usize>().ok()?.min(length);
        return (suffix > 0).then_some((length - suffix, length - 1));
    }
    let start = start.parse::<usize>().ok()?;
    let end = if end.is_empty() {
        length - 1
    } else {
        end.parse::<usize>().ok()?.min(length - 1)
    };
    (start < length && start <= end).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::{BTreeMap, BTreeSet},
        io,
        sync::Mutex,
    };

    use axum::body::to_bytes;
    use opentelemetry::{metrics::MeterProvider as _, trace::TracerProvider as _};
    use opentelemetry_sdk::{
        metrics::{
            InMemoryMetricExporter, SdkMeterProvider,
            data::{AggregatedMetrics, Metric, MetricData},
        },
        trace::{InMemorySpanExporter, SdkTracerProvider},
    };
    use tower::ServiceExt as _;
    use tracing_subscriber::{Layer as _, layer::SubscriberExt as _};

    use crate::storage::InMemoryObjectStore;

    const PRIVATE_SENTINELS: [&str; 5] = [
        "private-model-id",
        "private-query-value",
        "private-authorization-token",
        "private-source-body",
        "private-error-response",
    ];

    fn rendered(glb: &'static [u8]) -> crate::model::RenderedOutput {
        let summary = crate::model::ModelOutputSummaryRecord {
            drawing: false,
            instructions: false,
            instruction_pages: None,
            printable: None,
            output_id: "primary".to_owned(),
            role: crate::model::OutputRoleRecord::Assembly,
            primary: true,
            facts: crate::model::GeometryFactsRecord {
                volume_cubic_millimeters: 24.0,
                size_millimeters: crate::model::GeometrySizeRecord {
                    x: 2.0,
                    y: 3.0,
                    z: 4.0,
                },
            },
        };
        crate::model::RenderedOutput {
            manifest: crate::model::OutputManifest {
                format: crate::model::OutputManifest::FORMAT.to_owned(),
                outputs: vec![summary.clone()],
            }
            .canonical_bytes()
            .expect("manifest"),
            outputs: vec![crate::model::RenderedModelOutput {
                drawing: None,
                instructions: Vec::new(),
                summary,
                glb: bytes::Bytes::from_static(glb),
                preview: bytes::Bytes::from_static(b"<svg></svg>"),
                projections: crate::model::TechnicalProjectionImages::all(
                    bytes::Bytes::from_static(b"png"),
                ),
                shaded: Some(crate::model::ShadedProjectionImages::all(
                    bytes::Bytes::from_static(b"shaded-png"),
                )),
            }],
        }
    }

    #[derive(Clone, Debug, Default)]
    struct RecordingWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for RecordingWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("recording writer").extend(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn attribute_map<'a>(
        attributes: impl Iterator<Item = &'a KeyValue>,
    ) -> BTreeMap<String, String> {
        attributes
            .map(|attribute| {
                (
                    attribute.key.as_str().to_owned(),
                    attribute.value.to_string(),
                )
            })
            .collect()
    }

    fn metric_attribute_maps(metric: &Metric) -> Vec<BTreeMap<String, String>> {
        match metric.data() {
            AggregatedMetrics::I64(MetricData::Sum(sum)) => sum
                .data_points()
                .map(|point| attribute_map(point.attributes()))
                .collect(),
            AggregatedMetrics::U64(MetricData::Sum(sum)) => sum
                .data_points()
                .map(|point| attribute_map(point.attributes()))
                .collect(),
            AggregatedMetrics::F64(MetricData::Histogram(histogram)) => histogram
                .data_points()
                .map(|point| attribute_map(point.attributes()))
                .collect(),
            data => panic!("unexpected metric data: {data:?}"),
        }
    }

    fn assert_no_private_sentinels(signal: &str, contents: &str) {
        for sentinel in PRIVATE_SENTINELS {
            assert!(!contents.contains(sentinel), "{signal} leaked {sentinel}");
        }
    }

    fn assert_stdout_request_event(output: &RecordingWriter) {
        let stdout = String::from_utf8(output.0.lock().expect("recording writer").clone())
            .expect("UTF-8 stdout");
        assert_no_private_sentinels("stdout", &stdout);
        let events = stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON event"))
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 1, "unexpected stdout events: {stdout}");
        let event = events[0].as_object().expect("event object");
        let allowed_event_fields = BTreeSet::from([
            "duration_seconds",
            "http.outcome",
            "http.request.method",
            "http.response.status_code",
            "http.route",
            "level",
            "message",
            "span_id",
            "target",
            "timestamp",
            "trace_id",
        ]);
        assert!(
            event
                .keys()
                .all(|key| allowed_event_fields.contains(key.as_str()))
        );
        assert_eq!(event["http.request.method"], "POST");
        assert_eq!(event["http.route"], "/models/{model_id}");
        assert_eq!(event["http.outcome"], "error");
        assert_eq!(event["http.response.status_code"], 503);
        assert_eq!(event["message"], "http request completed");
        assert!(event["duration_seconds"].is_number());
    }

    #[test]
    fn startup_reconciliation_logs_only_the_repository_error_kind() {
        let output = RecordingWriter::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .event_format(crate::observability::JsonEventFormatter)
                .with_writer(move || writer.clone())
                .with_filter(crate::observability::json_filter()),
        );

        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(
                startup_reconciliation_error(RepositoryError::Conflict),
                "startup reconciliation failed"
            );
        });

        let stdout = String::from_utf8(output.0.lock().expect("recording writer").clone())
            .expect("UTF-8 stdout");
        let event = serde_json::from_str::<serde_json::Value>(stdout.trim()).expect("JSON event");
        assert_eq!(event["level"], "ERROR");
        assert_eq!(event["message"], "startup reconciliation failed");
        assert_eq!(event["repository.error.kind"], "conflict");
        assert_eq!(
            event
                .as_object()
                .expect("event object")
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "level",
                "message",
                "repository.error.kind",
                "target",
                "timestamp",
            ])
        );
    }

    #[test]
    fn startup_rollout_recovery_logs_only_the_repository_error_kind() {
        let output = RecordingWriter::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .event_format(crate::observability::JsonEventFormatter)
                .with_writer(move || writer.clone())
                .with_filter(crate::observability::json_filter()),
        );

        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(
                startup_rollout_recovery_error(RepositoryError::Corrupt),
                "startup model release rollout recovery failed"
            );
        });

        let stdout = String::from_utf8(output.0.lock().expect("recording writer").clone())
            .expect("UTF-8 stdout");
        assert_no_private_sentinels("stdout", &stdout);
        let event = serde_json::from_str::<serde_json::Value>(stdout.trim()).expect("JSON event");
        assert_eq!(event["level"], "ERROR");
        assert_eq!(
            event["message"],
            "startup model release rollout recovery failed"
        );
        assert_eq!(event["repository.error.kind"], "corrupt");
        assert_eq!(
            event
                .as_object()
                .expect("event object")
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "level",
                "message",
                "repository.error.kind",
                "target",
                "timestamp",
            ])
        );
    }

    fn assert_request_span(span_exporter: &InMemorySpanExporter) {
        let spans = span_exporter.get_finished_spans().expect("exported spans");
        let request_span = spans
            .iter()
            .find(|span| span.name == "http.server.request")
            .expect("HTTP request span");
        assert_no_private_sentinels("span", &format!("{request_span:?}"));
        let http_span_attributes = attribute_map(
            request_span
                .attributes
                .iter()
                .filter(|attribute| attribute.key.as_str().starts_with("http.")),
        );
        assert_eq!(
            http_span_attributes,
            BTreeMap::from([
                ("http.outcome".to_owned(), "error".to_owned()),
                ("http.request.method".to_owned(), "POST".to_owned()),
                ("http.response.status_code".to_owned(), "503".to_owned()),
                ("http.route".to_owned(), "/models/{model_id}".to_owned()),
            ])
        );
    }

    fn assert_request_metrics(metric_exporter: &InMemoryMetricExporter) {
        let exported_metrics = metric_exporter
            .get_finished_metrics()
            .expect("exported metrics");
        assert_no_private_sentinels("metrics", &format!("{exported_metrics:?}"));
        let mut observed_names = BTreeSet::new();
        for metric in exported_metrics
            .iter()
            .flat_map(opentelemetry_sdk::metrics::data::ResourceMetrics::scope_metrics)
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        {
            observed_names.insert(metric.name());
            let expected = if metric.name() == "http.server.active_requests" {
                BTreeMap::from([
                    ("http.request.method".to_owned(), "POST".to_owned()),
                    ("http.route".to_owned(), "/models/{model_id}".to_owned()),
                ])
            } else {
                BTreeMap::from([
                    ("http.outcome".to_owned(), "error".to_owned()),
                    ("http.request.method".to_owned(), "POST".to_owned()),
                    ("http.response.status_code".to_owned(), "503".to_owned()),
                    ("http.route".to_owned(), "/models/{model_id}".to_owned()),
                ])
            };
            assert_eq!(
                metric_attribute_maps(metric),
                [expected],
                "attributes for {}",
                metric.name()
            );
        }
        assert_eq!(
            observed_names,
            BTreeSet::from([
                "http.server.active_requests",
                "http.server.request.count",
                "http.server.request.duration",
            ])
        );
    }

    #[test]
    fn parses_single_byte_ranges() {
        assert_eq!(parse_range("bytes=2-5", 10), Some((2, 5)));
        assert_eq!(parse_range("bytes=7-", 10), Some((7, 9)));
        assert_eq!(parse_range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(parse_range("bytes=11-12", 10), None);
        assert_eq!(parse_range("bytes=1-2,4-5", 10), None);
    }

    #[test]
    fn telemetry_methods_and_fallback_routes_are_bounded() {
        for (method, expected) in [
            (Method::GET, "GET"),
            (Method::POST, "POST"),
            (Method::from_bytes(b"CUSTOM").expect("method"), "OTHER"),
        ] {
            assert_eq!(bounded_http_method(&method), expected);
        }
        assert_eq!(stable_path_class("/mcp"), "/mcp");
        assert_eq!(
            stable_path_class("/oauth/authorize?code=secret"),
            "/oauth/*"
        );
        assert_eq!(stable_path_class("/models/private-id"), "unmatched");
    }

    #[tokio::test]
    async fn probes_bypass_http_telemetry() {
        let metrics = HttpMetrics::new();
        let router = Router::new()
            .route("/health", get(|| async { StatusCode::OK }))
            .route("/ready", get(|| async { StatusCode::OK }))
            .route("/normal", get(|| async { StatusCode::NO_CONTENT }))
            .layer(middleware::from_fn({
                let metrics = metrics.clone();
                move |request, next| instrument_request(request, next, metrics.clone())
            }));

        for path in ["/health", "/ready"] {
            let response = router
                .clone()
                .oneshot(
                    axum::http::Request::get(path)
                        .body(Body::empty())
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert_eq!(
            metrics
                .completed_requests
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert_eq!(
            metrics
                .active_balance
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );

        let response = router
            .oneshot(
                axum::http::Request::get("/normal?private=value")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            metrics
                .completed_requests
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(
            metrics
                .active_balance
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn emitted_http_signals_exclude_request_and_error_data() {
        const CHILD_ENV: &str = "FAKTORY_TELEMETRY_EMISSION_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            let child =
                std::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args([
                        "--exact",
                        "app::tests::emitted_http_signals_exclude_request_and_error_data",
                    ])
                    .env(CHILD_ENV, "1")
                    .output()
                    .expect("isolated telemetry test");
            assert!(
                child.status.success(),
                "isolated telemetry test failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }
        assert_emitted_http_signals();
    }

    fn assert_emitted_http_signals() {
        let span_exporter = InMemorySpanExporter::default();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(span_exporter.clone())
            .build();
        let tracer = tracer_provider.tracer("faktory-test");
        let metric_exporter = InMemoryMetricExporter::default();
        let meter_provider = SdkMeterProvider::builder()
            .with_periodic_exporter(metric_exporter.clone())
            .build();
        let metrics = HttpMetrics::from_meter(meter_provider.meter("faktory.http"));
        let output = RecordingWriter::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(tracer))
            .with(
                tracing_subscriber::fmt::layer()
                    .event_format(crate::observability::JsonEventFormatter)
                    .with_writer(move || writer.clone())
                    .with_filter(crate::observability::json_filter()),
            )
            .with(crate::observability::trace_filter());
        let dispatch = tracing::Dispatch::new(subscriber);
        tracing::dispatcher::with_default(&dispatch, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime")
                .block_on(async {
                    let router = Router::new()
                        .route(
                            "/models/{model_id}",
                            axum::routing::post(|| async {
                                (StatusCode::SERVICE_UNAVAILABLE, "private-error-response")
                            }),
                        )
                        .layer(middleware::from_fn(move |request, next| {
                            instrument_request(request, next, metrics.clone())
                        }));
                    let response = router
                        .oneshot(
                            Request::post("/models/private-model-id?token=private-query-value")
                                .header(header::AUTHORIZATION, "Bearer private-authorization-token")
                                .body(Body::from("private-source-body"))
                                .expect("request"),
                        )
                        .await
                        .expect("response");
                    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert_eq!(
                        to_bytes(response.into_body(), 1024)
                            .await
                            .expect("response body"),
                        "private-error-response"
                    );
                });
        });
        tracer_provider.force_flush().expect("flush spans");
        meter_provider.force_flush().expect("flush metrics");
        assert_stdout_request_event(&output);
        assert_request_span(&span_exporter);
        assert_request_metrics(&metric_exporter);
    }

    #[test]
    fn dropped_request_is_finalized_as_cancelled() {
        let metrics = HttpMetrics::new();
        let guard = RequestMetricsGuard::new(
            metrics.clone(),
            tracing::info_span!("http.server.request"),
            "POST".to_owned(),
            "/mcp".to_owned(),
        );
        assert_eq!(
            metrics
                .active_balance
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        drop(guard);
        assert_eq!(
            metrics
                .active_balance
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert_eq!(
            metrics
                .completed_requests
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn production_transport_gate_accepts_only_grpc_web_content_types() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/grpc"),
        );
        assert!(!is_grpc_web(&headers));
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/grpc-web+proto"),
        );
        assert!(is_grpc_web(&headers));
    }

    fn disabled_config() -> AppConfig {
        AppConfig {
            auth: AuthConfig::Disabled,
            public_base_url: "http://127.0.0.1:3000".to_owned(),
            companion_origin: None,
            static_directory: None,
            render: RenderConfig {
                command: vec!["/usr/bin/false".to_owned()],
                queue_capacity: 2,
                concurrency: 1,
                timeout: std::time::Duration::from_secs(1),
                max_output_bytes: 1024,
            },
            visual: VisualRendererConfig::Disabled,
            watch_capacity: 4,
        }
    }

    #[test]
    fn companion_origin_requires_exact_separate_secure_origin() {
        let public = "https://app.example.test/";
        assert!(validate_companion_origin(None, public, false).is_ok());
        for origin in [
            "https://companion.example.test",
            "http://localhost:4100",
            "http://127.0.0.1:4100",
            "http://[::1]:4100",
        ] {
            assert!(
                validate_companion_origin(Some(origin), public, false).is_ok(),
                "rejected {origin}"
            );
        }
        for origin in [
            "",
            "https://app.example.test",
            "https://app.example.test:443",
            "https://companion.example.test/",
            "https://companion.example.test/path",
            "https://user:secret@companion.example.test",
            "https://companion.example.test?x",
            "https://companion.example.test#x",
            "http://companion.example.test",
            "http://localhost.evil.test:4100",
            "javascript:alert(1)",
            "data:text/html,x",
            "https://COMPANION.example.test",
            " https://companion.example.test",
        ] {
            assert_eq!(
                validate_companion_origin(Some(origin), public, false).unwrap_err(),
                "invalid companion origin configuration",
                "accepted {origin}"
            );
        }
        for public in [
            "https://app.example.test/path",
            "https://secret@app.example.test",
            "https://app.example.test?x",
            "https://app.example.test#x",
            "data:text/html,x",
        ] {
            assert!(
                validate_companion_origin(Some("https://companion.example.test"), public, false)
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn companion_private_http_is_only_allowed_with_explicit_disabled_auth() {
        let public = "http://172.16.1.40:8080";
        for origin in [
            "http://172.16.1.40:8082",
            "http://10.0.0.2:8082",
            "http://192.168.1.2:8082",
            "http://169.254.1.2:8082",
            "http://[fd00::2]:8082",
        ] {
            assert!(validate_companion_origin(Some(origin), public, true).is_ok());
            assert!(validate_companion_origin(Some(origin), public, false).is_err());
        }
        for origin in [
            public,
            "http://8.8.8.8:8082",
            "http://companion.example.test:8082",
            "http://172.16.1.40:8082/path",
            "http://172.16.1.40:8082/",
        ] {
            assert!(validate_companion_origin(Some(origin), public, true).is_err());
        }
        let mut config = disabled_config();
        config.public_base_url = public.into();
        config.companion_origin = Some("http://172.16.1.40:8082".into());
        let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), config)
            .await
            .unwrap();
        let response = artifact_request(runtime.router(), "/runtime-config".into()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"companion_origin": "http://172.16.1.40:8082"})
        );
    }

    #[tokio::test]
    async fn runtime_config_disabled_mode_returns_only_public_origin_without_caching() {
        for origin in [None, Some("https://companion.example.test".to_owned())] {
            let mut config = disabled_config();
            config.companion_origin = origin.clone();
            let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), config)
                .await
                .unwrap();
            let response = artifact_request(runtime.router(), "/runtime-config".into()).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
            assert_eq!(
                response.headers()[header::X_CONTENT_TYPE_OPTIONS],
                "nosniff"
            );
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"companion_origin": origin})
            );
        }
        let mut invalid = disabled_config();
        invalid.companion_origin = Some(invalid.public_base_url.clone());
        assert_eq!(
            build_runtime(Arc::new(InMemoryObjectStore::default()), invalid)
                .await
                .unwrap_err(),
            "invalid companion origin configuration"
        );
    }

    #[test]
    fn visual_configuration_debug_omits_internal_endpoint() {
        let config = VisualRendererConfig::Http {
            base_url: "http://private-renderer.internal:9876".to_owned(),
            timeout: Duration::from_secs(3),
        };
        let debug = format!("{config:?}");
        assert!(debug.contains("3s"));
        assert!(!debug.contains("private-renderer"));
    }

    async fn artifact_request(router: Router, path: String) -> Response {
        artifact_request_with_header(router, path, None).await
    }

    async fn completed_companion_model(
        runtime: &Runtime,
        id: &str,
        html: &str,
    ) -> crate::model::ModelRecord {
        use crate::model::project::ProjectFile;
        let model = runtime
            .repository()
            .create_project_from_files(
                id,
                "Companion",
                vec![
                    ProjectFile {
                        path: "main.py".into(),
                        content: "first # private-python-sentinel".into(),
                    },
                    ProjectFile {
                        path: "companion/index.html".into(),
                        content: html.into(),
                    },
                    ProjectFile {
                        path: "private.json".into(),
                        content: "private-project-sentinel".into(),
                    },
                ],
                "main.py".into(),
                vec![],
                "private-guidance-sentinel",
            )
            .await
            .expect("project");
        runtime
            .repository()
            .complete_render(
                &model.id,
                &model.desired_source_revision,
                rendered(b"glTF-companion"),
            )
            .await
            .expect("render");
        model
    }

    async fn companion_auth_fixture() -> (
        waltr_server::access_auth::AccessAuthenticator,
        waltr_server::access_auth::AccessAuthStore,
        tempfile::TempDir,
        String,
    ) {
        use waltr_server::{
            access_auth::{
                AccessAuthConfig, AccessAuthHttpClient, AccessAuthStore, AccessAuthenticator,
                OidcConfig,
            },
            persistence::{DatabaseConfig, Persistence},
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let metadata = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/jwks"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "code_challenge_methods_supported": ["S256"],
            "id_token_signing_alg_values_supported": ["RS256"],
            "token_endpoint_auth_methods_supported": ["none"]
        });
        let provider = Router::new()
            .route("/.well-known/openid-configuration", get(move || { let metadata = metadata.clone(); async move { axum::Json(metadata) } }))
            .route("/jwks", get(|| async { axum::Json(serde_json::json!({"keys": [{"kty": "RSA", "kid": "fixture", "alg": "RS256", "use": "sig", "n": "AQAB", "e": "AQAB"}]})) }));
        let task = tokio::spawn(async move {
            axum::serve(listener, provider).await.unwrap();
        });
        let directory = tempfile::tempdir().unwrap();
        let persistence = Persistence::initialize(
            DatabaseConfig::from_sqlite_paths(
                directory.path().join("auth.sqlite"),
                directory.path().join("mcp.sqlite"),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let config = OidcConfig::new(
            issuer.clone(),
            "companion-browser",
            None,
            "http://127.0.0.1/oidc/callback",
            "companion-api",
            vec!["openid".into()],
            Duration::from_hours(1),
            true,
            true,
        )
        .unwrap();
        let auth = AccessAuthenticator::initialize(
            AccessAuthConfig::oidc(config),
            &persistence,
            AccessAuthHttpClient::build(reqwest::Client::builder()).unwrap(),
        )
        .await
        .unwrap();
        task.abort();
        (auth, AccessAuthStore::new(&persistence), directory, issuer)
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "browser-session lifecycle for both protected companion endpoints"
    )]
    async fn companion_requires_browser_cookie_and_never_accepts_bearer_or_invalid_sessions() {
        use waltr_server::access_auth::{BrowserSession, BrowserSessionTokenDigest};
        let (auth, store, _directory, issuer) = companion_auth_fixture().await;
        let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), disabled_config())
            .await
            .unwrap();
        let model = completed_companion_model(&runtime, "page", "<p>Authenticated page</p>").await;
        // Production wraps this same artifact router with this exact middleware.
        let router = runtime.router().layer(middleware::from_fn_with_state(
            auth,
            require_browser_session,
        ));
        let path = format!(
            "/artifacts/{}/{}/companion",
            model.id, model.desired_source_revision
        );
        for header in [
            None,
            Some((
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer private-bearer"),
            )),
            Some((
                header::COOKIE,
                HeaderValue::from_static("waltr-session-local=invalid"),
            )),
        ] {
            let config_response = artifact_request_with_header(
                router.clone(),
                "/runtime-config".into(),
                header.clone(),
            )
            .await;
            assert_eq!(config_response.status(), StatusCode::SEE_OTHER);
            assert!(
                to_bytes(config_response.into_body(), 1024)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let response = artifact_request_with_header(router.clone(), path.clone(), header).await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert!(
                response.headers()[header::LOCATION]
                    .to_str()
                    .unwrap()
                    .starts_with("/oidc/login?return_to=")
            );
            assert!(
                to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        let now = std::time::SystemTime::now();
        let digest = BrowserSessionTokenDigest::from_token("fixture-session");
        store
            .insert_browser_session(&BrowserSession {
                token_digest: digest.clone(),
                issuer,
                client_id: "companion-browser".into(),
                subject: "owner".into(),
                created_at: now,
                expires_at: now + Duration::from_mins(1),
                last_seen_at: now,
            })
            .await
            .unwrap();
        let cookie = Some((
            header::COOKIE,
            HeaderValue::from_static("waltr-session-local=fixture-session"),
        ));
        assert_eq!(
            artifact_request_with_header(router.clone(), path.clone(), cookie.clone())
                .await
                .status(),
            StatusCode::OK
        );
        let config_response =
            artifact_request_with_header(router.clone(), "/runtime-config".into(), cookie.clone())
                .await;
        assert_eq!(config_response.status(), StatusCode::OK);
        assert_eq!(
            config_response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        assert_eq!(
            config_response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        store
            .revoke_browser_session(&digest, std::time::SystemTime::now())
            .await
            .unwrap();
        assert_eq!(
            artifact_request_with_header(router.clone(), "/runtime-config".into(), cookie.clone())
                .await
                .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            artifact_request_with_header(router, path, cookie)
                .await
                .status(),
            StatusCode::SEE_OTHER
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn companion_json_confidentiality_absence_and_independent_errors() {
        let (runtime, absent) = runtime_with_completed_model().await;
        let absent_response = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/companion",
                absent.id, absent.desired_source_revision
            ),
        )
        .await;
        assert_eq!(absent_response.status(), StatusCode::NOT_FOUND);
        let valid =
            completed_companion_model(&runtime, "page", "<main><h1>Dimensions</h1></main>").await;
        let response = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/companion",
                valid.id, valid.desired_source_revision
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-cache"
        );
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["format"], "faktory-companion-v1");
        assert_eq!(payload["revision"], valid.desired_source_revision);
        assert_eq!(payload["kit_version"], "1");
        assert_eq!(payload["html"], "<main><h1>Dimensions</h1></main>");
        assert_eq!(payload.as_object().unwrap().len(), 6);
        for secret in [
            "private-python-sentinel",
            "private-project-sentinel",
            "private-guidance-sentinel",
            "AGENTS.md",
            "main.py",
            "private.json",
        ] {
            assert!(!String::from_utf8_lossy(&body).contains(secret));
        }
        for suffix in [
            "companion/main.py",
            "companion/assets/../private.json",
            "private.json",
            "companion/index.html",
        ] {
            assert_ne!(
                artifact_request(
                    runtime.router(),
                    format!(
                        "/artifacts/{}/{}/{suffix}",
                        valid.id, valid.desired_source_revision
                    )
                )
                .await
                .status(),
                StatusCode::OK
            );
        }
        let invalid = completed_companion_model(
            &runtime,
            "unsafe-page",
            "<script>private-authored-script</script>",
        )
        .await;
        let response = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/companion",
                invalid.id, invalid.desired_source_revision
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"],
            "companion contains unsupported or invalid content"
        );
        assert!(!String::from_utf8_lossy(&body).contains("private-authored-script"));
        assert_eq!(
            artifact_request(
                runtime.router(),
                format!(
                    "/artifacts/{}/{}/model.glb",
                    invalid.id, invalid.desired_source_revision
                )
            )
            .await
            .status(),
            StatusCode::OK
        );
        let record = runtime
            .repository()
            .get_model(&invalid.id)
            .await
            .unwrap()
            .record;
        assert_eq!(record.render_state, crate::model::StoredRenderState::Ready);
        assert!(record.render_error.is_empty());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn companion_exact_current_successful_revision_preserves_last_good_page() {
        let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), disabled_config())
            .await
            .unwrap();
        let first = completed_companion_model(&runtime, "page", "<p>Page</p>").await;
        let path = format!(
            "/artifacts/{}/{}/companion",
            first.id, first.desired_source_revision
        );
        let replacement = runtime
            .repository()
            .edit_project(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(
                    &crate::model::project::ProjectEdit::new(vec![
                        crate::model::project::ProjectOperation::FilePatch {
                            path: "companion/index.html".into(),
                            patches: vec![crate::model::project::ExactPatch {
                                old: "Page".into(),
                                new: "New page".into(),
                            }],
                        },
                    ])
                    .unwrap(),
                ),
            )
            .await
            .unwrap()
            .record;
        let new_path = format!(
            "/artifacts/{}/{}/companion",
            first.id, replacement.desired_source_revision
        );
        assert_eq!(
            artifact_request(runtime.router(), new_path.clone())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        runtime
            .repository()
            .fail_render(
                &first.id,
                &replacement.desired_source_revision,
                "safe failure",
            )
            .await
            .unwrap();
        assert_eq!(
            artifact_request(runtime.router(), path.clone())
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            artifact_request(runtime.router(), new_path.clone())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        runtime.repository().retry_render(&first.id).await.unwrap();
        runtime
            .repository()
            .complete_render(
                &first.id,
                &replacement.desired_source_revision,
                rendered(b"glTF-new"),
            )
            .await
            .unwrap();
        assert_eq!(
            artifact_request(runtime.router(), path).await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            artifact_request(runtime.router(), new_path).await.status(),
            StatusCode::OK
        );
        for revision in ["invalid".to_owned(), "0".repeat(64)] {
            assert_eq!(
                artifact_request(
                    runtime.router(),
                    format!("/artifacts/{}/{revision}/companion", first.id)
                )
                .await
                .status(),
                StatusCode::NOT_FOUND
            );
        }
    }

    async fn artifact_request_with_header(
        router: Router,
        path: String,
        header: Option<(header::HeaderName, HeaderValue)>,
    ) -> Response {
        let mut request = axum::http::Request::builder().uri(path);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        router
            .oneshot(request.body(Body::empty()).expect("request"))
            .await
            .expect("router response")
    }

    async fn runtime_with_completed_model() -> (Runtime, crate::model::ModelRecord) {
        runtime_with_completed_model_config(disabled_config()).await
    }

    async fn runtime_with_completed_model_config(
        config: AppConfig,
    ) -> (Runtime, crate::model::ModelRecord) {
        let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), config)
            .await
            .expect("runtime");
        let model = runtime
            .repository()
            .create_model("part", "Part", b"first")
            .await
            .expect("first source");
        let mut output = rendered(b"glTF-artifact");
        let secondary_summary = crate::model::ModelOutputSummaryRecord {
            drawing: false,
            instructions: false,
            instruction_pages: None,
            printable: None,
            output_id: "fastener".to_owned(),
            role: crate::model::OutputRoleRecord::Part,
            primary: false,
            facts: output.outputs[0].summary.facts,
        };
        output.outputs.insert(
            0,
            crate::model::RenderedModelOutput {
                drawing: None,
                instructions: Vec::new(),
                summary: secondary_summary.clone(),
                glb: bytes::Bytes::from_static(b"secondary-glTF"),
                preview: bytes::Bytes::from_static(b"<svg id=\"fastener\"></svg>"),
                projections: crate::model::TechnicalProjectionImages::all(
                    bytes::Bytes::from_static(b"secondary-png"),
                ),
                shaded: None,
            },
        );
        output.manifest = crate::model::OutputManifest {
            format: crate::model::OutputManifest::FORMAT.to_owned(),
            outputs: vec![secondary_summary, output.outputs[1].summary.clone()],
        }
        .canonical_bytes()
        .expect("manifest");
        runtime
            .repository()
            .complete_render(&model.id, &model.desired_source_revision, output)
            .await
            .expect("first render");
        (runtime, model)
    }

    fn stl_fixture() -> Vec<u8> {
        let mut bytes = vec![0; 134];
        bytes[80..84].copy_from_slice(&1_u32.to_le_bytes());
        bytes[84..88].copy_from_slice(&1_f32.to_le_bytes());
        bytes
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stl_miss_hit_selected_outputs_and_current_revision() {
        let directory = tempfile::tempdir().expect("fixture dir");
        let fixture = directory.path().join("fixture.stl");
        let count = directory.path().join("count");
        tokio::fs::write(&fixture, stl_fixture())
            .await
            .expect("fixture");
        let mut config = disabled_config();
        config.render.command = vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "cp '{}' \"$4\"; printf x >> '{}'",
                fixture.display(),
                count.display()
            ),
        ];
        let (runtime, model) = runtime_with_completed_model_config(config).await;
        let path = format!(
            "/artifacts/{}/{}/outputs/fastener/model.stl",
            model.id, model.desired_source_revision
        );
        let first = artifact_request(runtime.router(), path.clone()).await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(first.headers()[header::CONTENT_TYPE], "model/stl");
        assert_eq!(
            first.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"part-fastener.stl\""
        );
        assert_eq!(first.headers()[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(first.headers()[header::CONTENT_LENGTH], "134");
        assert_eq!(
            first.headers()[header::ETAG],
            format!("\"stl-v1:{}:fastener\"", model.desired_source_revision)
        );
        assert_eq!(
            to_bytes(first.into_body(), 1024).await.expect("STL"),
            stl_fixture()
        );
        let cached = artifact_request_with_header(
            runtime.router(),
            path.clone(),
            Some((
                header::IF_NONE_MATCH,
                HeaderValue::from_str(&format!(
                    "\"stl-v1:{}:fastener\"",
                    model.desired_source_revision
                ))
                .expect("etag"),
            )),
        )
        .await;
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[header::CONTENT_LENGTH], "0");
        assert_eq!(tokio::fs::read(&count).await.expect("count"), b"x");
        assert_eq!(
            artifact_request(runtime.router(), path.replace("fastener", "missing"))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            artifact_request(
                runtime.router(),
                path.replace(&model.desired_source_revision, &"0".repeat(64))
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        let primary = artifact_request(runtime.router(), path.replace("fastener", "primary")).await;
        assert_eq!(primary.status(), StatusCode::OK);
        assert_eq!(tokio::fs::read(&count).await.expect("count"), b"xx");
        assert_stl_current_revision(&runtime, &model, path).await;
    }

    #[cfg(unix)]
    async fn assert_stl_current_revision(
        runtime: &Runtime,
        model: &crate::model::ModelRecord,
        path: String,
    ) {
        let replacement = runtime
            .repository()
            .edit_model(
                &model.id,
                &model.desired_source_revision,
                None,
                Some(&[crate::model::SourcePatch {
                    old: "first".into(),
                    new: "replacement".into(),
                }]),
            )
            .await
            .expect("edit")
            .record;
        runtime
            .repository()
            .fail_render(
                &model.id,
                &replacement.desired_source_revision,
                "safe failure",
            )
            .await
            .expect("fail");
        assert_eq!(
            artifact_request(runtime.router(), path.clone())
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            artifact_request(
                runtime.router(),
                format!(
                    "/artifacts/{}/{}/outputs/primary/model.stl",
                    model.id, replacement.desired_source_revision
                )
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        runtime
            .repository()
            .retry_render(&model.id)
            .await
            .expect("retry");
        runtime
            .repository()
            .complete_render(
                &model.id,
                &replacement.desired_source_revision,
                rendered(b"glTF-new"),
            )
            .await
            .expect("new success");
        assert_eq!(
            artifact_request(runtime.router(), path).await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stl_concurrent_requests_deduplicate_and_failures_preserve_render_state() {
        let directory = tempfile::tempdir().expect("fixture dir");
        let fixture = directory.path().join("fixture.stl");
        let count = directory.path().join("count");
        tokio::fs::write(&fixture, stl_fixture())
            .await
            .expect("fixture");
        let mut config = disabled_config();
        config.render.command = vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "sleep 0.1; cp '{}' \"$4\"; printf x >> '{}'",
                fixture.display(),
                count.display()
            ),
        ];
        let (runtime, model) = runtime_with_completed_model_config(config).await;
        let path = format!(
            "/artifacts/{}/{}/outputs/primary/model.stl",
            model.id, model.desired_source_revision
        );
        let (a, b) = tokio::join!(
            artifact_request(runtime.router(), path.clone()),
            artifact_request(runtime.router(), path)
        );
        assert_eq!(a.status(), StatusCode::OK);
        assert_eq!(b.status(), StatusCode::OK);
        assert_eq!(tokio::fs::read(&count).await.expect("count"), b"x");
        assert_eq!(
            runtime
                .repository()
                .get_model(&model.id)
                .await
                .expect("model")
                .record
                .render_state,
            crate::model::StoredRenderState::Ready
        );
        let mut config = disabled_config();
        config.render.command = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'renderer_error=invalid_geometry\\n' >&2; exit 1".into(),
        ];
        let (runtime, model) = runtime_with_completed_model_config(config).await;
        let path = format!(
            "/artifacts/{}/{}/outputs/primary/model.stl",
            model.id, model.desired_source_revision
        );
        assert_eq!(
            artifact_request(runtime.router(), path.clone())
                .await
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            runtime
                .repository()
                .get_model(&model.id)
                .await
                .expect("model")
                .record
                .render_state,
            crate::model::StoredRenderState::Ready
        );
        let mut config = disabled_config();
        config.render.timeout = Duration::from_millis(50);
        config.render.command = vec!["/bin/sh".into(), "-c".into(), "sleep 2".into()];
        let (runtime, model) = runtime_with_completed_model_config(config).await;
        let path = format!(
            "/artifacts/{}/{}/outputs/primary/model.stl",
            model.id, model.desired_source_revision
        );
        assert_eq!(
            artifact_request(runtime.router(), path).await.status(),
            StatusCode::GATEWAY_TIMEOUT
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stl_admission_is_bounded_without_blocking_render_queue() {
        let mut config = disabled_config();
        config.render.queue_capacity = 1;
        config.render.timeout = Duration::from_secs(2);
        config.render.command = vec!["/bin/sh".into(), "-c".into(), "sleep 0.3; exit 1".into()];
        let (runtime, model) = runtime_with_completed_model_config(config).await;
        let path = format!(
            "/artifacts/{}/{}/outputs/primary/model.stl",
            model.id, model.desired_source_revision
        );
        let first = tokio::spawn(artifact_request(runtime.router(), path.clone()));
        tokio::time::sleep(Duration::from_millis(30)).await;
        let second = tokio::spawn(artifact_request(runtime.router(), path.clone()));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            artifact_request(runtime.router(), path).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            first.await.expect("first").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            second.await.expect("second").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn preview_is_unavailable_before_first_success() {
        let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), disabled_config())
            .await
            .expect("runtime");
        let model = runtime
            .repository()
            .create_model("part", "Part", b"first")
            .await
            .expect("first source");
        let response = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/preview.svg",
                model.id, model.desired_source_revision
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn disabled_artifact_route_requires_no_session_and_serves_current_revision() {
        let (runtime, first) = runtime_with_completed_model().await;
        let path = format!(
            "/artifacts/{}/{}/model.glb",
            first.id, first.desired_source_revision
        );
        let response = artifact_request(runtime.router(), path).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(response.into_body(), 1024)
                .await
                .expect("artifact body"),
            bytes::Bytes::from_static(b"glTF-artifact")
        );
        let explicit = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/outputs/primary/model.glb",
                first.id, first.desired_source_revision
            ),
        )
        .await;
        assert_eq!(explicit.status(), StatusCode::OK);
        assert_eq!(
            explicit.headers()[header::ETAG],
            format!("\"{}:primary\"", first.desired_source_revision)
        );
        assert_eq!(
            to_bytes(explicit.into_body(), 1024)
                .await
                .expect("explicit artifact body"),
            bytes::Bytes::from_static(b"glTF-artifact")
        );
        let preview = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/preview.svg",
                first.id, first.desired_source_revision
            ),
        )
        .await;
        assert_eq!(preview.status(), StatusCode::OK);
        assert_eq!(preview.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert_eq!(
            preview.headers()[header::CACHE_CONTROL],
            "private, no-cache"
        );
        assert_eq!(preview.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            preview.headers()[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'; style-src 'unsafe-inline'; sandbox"
        );
        assert_eq!(
            preview.headers()[header::ETAG],
            format!("\"{}:primary\"", first.desired_source_revision)
        );
        assert_eq!(preview.headers()[header::CONTENT_LENGTH], "11");
        assert_eq!(
            to_bytes(preview.into_body(), 1024)
                .await
                .expect("preview body"),
            bytes::Bytes::from_static(b"<svg></svg>")
        );
        let missing_output = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/outputs/missing/preview.svg",
                first.id, first.desired_source_revision
            ),
        )
        .await;
        assert_eq!(missing_output.status(), StatusCode::NOT_FOUND);
        let secondary = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/outputs/fastener/model.glb",
                first.id, first.desired_source_revision
            ),
        )
        .await;
        assert_eq!(secondary.status(), StatusCode::OK);
        assert_eq!(
            secondary.headers()[header::ETAG],
            format!("\"{}:fastener\"", first.desired_source_revision)
        );
        assert_eq!(
            to_bytes(secondary.into_body(), 1024)
                .await
                .expect("secondary artifact body"),
            bytes::Bytes::from_static(b"secondary-glTF")
        );
        let wrong = artifact_request(
            runtime.router(),
            format!("/artifacts/{}/{}/model.glb", first.id, "0".repeat(64)),
        )
        .await;
        assert_eq!(wrong.status(), StatusCode::NOT_FOUND);
        let wrong_preview = artifact_request(
            runtime.router(),
            format!("/artifacts/{}/{}/preview.svg", first.id, "0".repeat(64)),
        )
        .await;
        assert_eq!(wrong_preview.status(), StatusCode::NOT_FOUND);
        for suffix in ["model.glb", "preview.svg"] {
            let malformed = artifact_request(
                runtime.router(),
                format!("/artifacts/{}/not-a-revision/{suffix}", first.id),
            )
            .await;
            assert_eq!(malformed.status(), StatusCode::NOT_FOUND);
        }
    }

    #[tokio::test]
    async fn artifact_conditionals_and_glb_ranges_follow_http_semantics() {
        let (runtime, first) = runtime_with_completed_model().await;
        let glb_path = format!(
            "/artifacts/{}/{}/model.glb",
            first.id, first.desired_source_revision
        );
        let preview_path = format!(
            "/artifacts/{}/{}/preview.svg",
            first.id, first.desired_source_revision
        );
        for path in [glb_path.clone(), preview_path.clone()] {
            for validator in [
                "*".to_owned(),
                format!("W/\"{}:primary\"", first.desired_source_revision),
            ] {
                let response = artifact_request_with_header(
                    runtime.router(),
                    path.clone(),
                    Some((
                        header::IF_NONE_MATCH,
                        HeaderValue::from_str(&validator).expect("validator"),
                    )),
                )
                .await;
                assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
                if path.ends_with("preview.svg") {
                    assert_eq!(response.headers()[header::CONTENT_LENGTH], "0");
                    assert_eq!(
                        response.headers()[header::CONTENT_SECURITY_POLICY],
                        "default-src 'none'; style-src 'unsafe-inline'; sandbox"
                    );
                }
            }
            let unrelated = artifact_request_with_header(
                runtime.router(),
                path,
                Some((
                    header::IF_NONE_MATCH,
                    HeaderValue::from_static("W/\"unrelated\""),
                )),
            )
            .await;
            assert_eq!(unrelated.status(), StatusCode::OK);
        }

        let range = artifact_request_with_header(
            runtime.router(),
            glb_path,
            Some((header::RANGE, HeaderValue::from_static("bytes=2-5"))),
        )
        .await;
        assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(range.headers()[header::CONTENT_TYPE], "model/gltf-binary");
        assert_eq!(range.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(range.headers()[header::CONTENT_RANGE], "bytes 2-5/13");
        assert_eq!(range.headers()[header::CONTENT_LENGTH], "4");
        assert_eq!(
            to_bytes(range.into_body(), 1024).await.expect("range body"),
            bytes::Bytes::from_static(b"TF-a")
        );
    }

    #[tokio::test]
    async fn retained_last_good_is_only_authorized_revision_after_failure() {
        let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), disabled_config())
            .await
            .expect("runtime");
        let first = runtime
            .repository()
            .create_model("part", "Part", b"first")
            .await
            .expect("first source");
        runtime
            .repository()
            .complete_render(
                &first.id,
                &first.desired_source_revision,
                rendered(b"glTF-old"),
            )
            .await
            .expect("first render");
        let replacement = runtime
            .repository()
            .edit_model(
                &first.id,
                &first.desired_source_revision,
                None,
                Some(&[crate::model::SourcePatch {
                    old: "first".to_owned(),
                    new: "replacement".to_owned(),
                }]),
            )
            .await
            .expect("replacement source")
            .record;
        runtime
            .repository()
            .fail_render(
                &replacement.id,
                &replacement.desired_source_revision,
                "safe failure",
            )
            .await
            .expect("replacement failure");
        let retained = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/model.glb",
                first.id, first.desired_source_revision
            ),
        )
        .await;
        assert_eq!(retained.status(), StatusCode::OK);
        let retained_preview = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/preview.svg",
                first.id, first.desired_source_revision
            ),
        )
        .await;
        assert_eq!(retained_preview.status(), StatusCode::OK);
        let failed = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/model.glb",
                replacement.id, replacement.desired_source_revision
            ),
        )
        .await;
        assert_eq!(failed.status(), StatusCode::NOT_FOUND);
        let failed_preview = artifact_request(
            runtime.router(),
            format!(
                "/artifacts/{}/{}/preview.svg",
                replacement.id, replacement.desired_source_revision
            ),
        )
        .await;
        assert_eq!(failed_preview.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn disabled_spa_grpc_web_and_mcp_routes_require_no_credentials() {
        let directory = tempfile::tempdir().expect("static directory");
        tokio::fs::write(directory.path().join("index.html"), b"Faktory SPA")
            .await
            .expect("write index");
        let mut config = disabled_config();
        config.static_directory = Some(directory.path().to_owned());
        let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), config)
            .await
            .expect("runtime");

        let spa = runtime
            .router()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .expect("SPA request"),
            )
            .await
            .expect("SPA response");
        assert_eq!(spa.status(), StatusCode::OK);

        let direct_spa_link = runtime
            .router()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/models/direct-link")
                    .body(Body::empty())
                    .expect("direct SPA request"),
            )
            .await
            .expect("direct SPA response");
        assert_eq!(direct_spa_link.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(direct_spa_link.into_body(), usize::MAX)
                .await
                .expect("read direct SPA response"),
            bytes::Bytes::from_static(b"Faktory SPA")
        );

        let grpc = runtime
            .router()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/faktory.v1.FaktoryService/ListModels")
                    .header(header::CONTENT_TYPE, "application/grpc-web+proto")
                    .header("te", "trailers")
                    .body(Body::from([0_u8, 0, 0, 0, 0].as_slice()))
                    .expect("gRPC-web request"),
            )
            .await
            .expect("gRPC-web response");
        assert_eq!(grpc.status(), StatusCode::OK);
        let grpc_body = to_bytes(grpc.into_body(), usize::MAX)
            .await
            .expect("read gRPC-web response");
        assert_eq!(grpc_body.first(), Some(&0), "missing unary response frame");
        assert!(
            grpc_body
                .windows(b"grpc-status:0".len())
                .any(|window| window == b"grpc-status:0"),
            "gRPC-web response did not report success"
        );

        let mcp = runtime
            .router()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("mcp-protocol-version", "2026-07-28")
                    .body(Body::from("{broken"))
                    .expect("MCP request"),
            )
            .await
            .expect("MCP response");
        assert_eq!(mcp.status(), StatusCode::BAD_REQUEST);
    }
}
