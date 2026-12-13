//! HTTP composition for MCP, OAuth, signed downloads, and health checks.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    auth::AuthConfig,
    mcp::FaktoryMcp,
    model::{Repository, RepositoryError},
    production::ProductionAuthRuntime,
    render::{RenderConfig, RenderQueue, StlCoordinator},
    storage::ObjectStore,
    visual::{HttpVisualRenderer, UnavailableVisualRenderer, VisualCoordinator, VisualRenderer},
};
use axum::{
    Router,
    body::Body,
    extract::{MatchedPath, State},
    http::{HeaderMap, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse as _, Response},
    routing::get,
};
use opentelemetry::{KeyValue, global};
use tower_http::trace::TraceLayer;
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub auth: AuthConfig,
    pub public_base_url: String,
    pub render: RenderConfig,
    pub visual: VisualRendererConfig,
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
    crate::migrations::run(store.clone())
        .await
        .map_err(startup_migration_error)?;
    let repository = Repository::new(store);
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
        AuthConfig::Disabled => build_router(&config, repository.clone(), renders.clone(), None)?,
        AuthConfig::Production(production_config) => {
            if production_config.public_base_url.trim_end_matches('/')
                != config.public_base_url.trim_end_matches('/')
            {
                return Err("production public base URLs must match".to_owned());
            }
            let production = Arc::new(ProductionAuthRuntime::initialize(production_config).await?);
            build_router(
                &config,
                repository.clone(),
                renders.clone(),
                Some((production_config, production)),
            )?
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

fn build_router(
    config: &AppConfig,
    repository: Repository,
    renders: RenderQueue,
    production: Option<(&crate::ProductionAuthConfig, Arc<ProductionAuthRuntime>)>,
) -> Result<Router, String> {
    let stl = StlCoordinator::new(repository.clone(), config.render.clone(), &renders);
    let mcp = FaktoryMcp::new(repository.clone(), renders, &config.public_base_url)?;
    let prints = mcp.print_router(stl);
    let readiness = match &production {
        Some((_, runtime)) => AuthReadiness::Production(runtime.clone()),
        None => AuthReadiness::Disabled,
    };
    let router = base_router(AppState {
        repository,
        readiness,
    })
    .merge(prints);
    let router = match production {
        Some((config, runtime)) => router
            .merge(runtime.oauth.router())
            .merge(runtime.oidc_owner.router())
            .merge(mcp.hosted_router(
                config.mcp_resource(),
                config.oauth_issuer(),
                runtime.oauth.clone(),
            )?),
        None => router.merge(mcp.router()),
    };
    Ok(with_http_telemetry(router))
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
        _ if path.starts_with("/oauth/") => "/oauth/*",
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

    fn disabled_config() -> AppConfig {
        AppConfig {
            auth: AuthConfig::Disabled,
            public_base_url: "http://127.0.0.1:3000".to_owned(),
            render: RenderConfig {
                command: vec!["/usr/bin/false".to_owned()],
                queue_capacity: 2,
                concurrency: 1,
                timeout: std::time::Duration::from_secs(1),
                max_output_bytes: 1024,
            },
            visual: VisualRendererConfig::Disabled,
        }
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

    #[tokio::test]
    async fn disabled_runtime_exposes_mcp_without_the_retired_site() {
        let runtime = build_runtime(Arc::new(InMemoryObjectStore::default()), disabled_config())
            .await
            .expect("runtime");
        for path in [
            "/",
            "/models/direct-link",
            "/runtime-config",
            "/oidc/callback",
            "/faktory.v1.FaktoryService/ListModels",
            "/artifacts/part/revision/model.glb",
        ] {
            let response = runtime
                .router()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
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
