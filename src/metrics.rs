// src/metrics.rs
//! Observability metrics using Prometheus.
//! Provides request latency histograms, error counters, and application-specific gauges.

use crate::AppState;
use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    middleware::Next,
    response::Response,
};
use prometheus::{
    Counter, CounterVec, Gauge, GaugeVec, Histogram, HistogramOpts, HistogramVec, Opts, Registry,
};
use std::{
    collections::HashMap,
    sync::Arc,
    sync::LazyLock,
    time::{Duration, Instant},
};
use thiserror::Error;

/// Request latency buckets in seconds: 1ms, 5ms, 10ms, 25ms, 50ms, 100ms, 250ms, 500ms, 1s, 2.5s, 5s, 10s
pub const REQUEST_LATENCY_BUCKETS: &[f64] = &[
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Global Prometheus registry.
pub static REGISTRY: LazyLock<Arc<Registry>> = LazyLock::new(|| Arc::new(Registry::new()));

/// Metric name constants.
pub const REQUEST_COUNT: &str = "http_requests_total";
pub const REJECTION_COUNT: &str = "http_request_rejections_total";

/// Failure to build a Prometheus metric collector.
///
/// Every descriptor in this module is a compile-time constant, so a
/// construction failure means a programming error. It is surfaced as an
/// error (never a panic) so `main` can refuse to start instead of running
/// with a broken metrics subsystem.
#[derive(Debug, Clone, Error)]
pub enum MetricsError {
    /// A metric could not be constructed from its descriptor.
    #[error("failed to construct metric `{metric}`: {reason}")]
    Construct {
        /// The metric name that failed to build.
        metric: &'static str,
        /// The underlying Prometheus error rendered as text.
        reason: String,
    },
}

/// Build a collector, mapping a Prometheus error into [`MetricsError`].
fn construct<T>(metric: &'static str, built: prometheus::Result<T>) -> Result<T, MetricsError> {
    built.map_err(|source| MetricsError::Construct {
        metric,
        reason: source.to_string(),
    })
}

/// Register a collector without letting a pre-existing metric abort startup.
///
/// [`REGISTRY`] is process-global, so a second `AppMetrics` build (or a
/// metric another subsystem already registered) must not panic. A duplicate
/// descriptor (`AlreadyReg`) and a same-name descriptor collision are both
/// logged and skipped: the freshly built collector stays usable for
/// in-process accounting, it is simply not exported a second time.
fn register_metric<C>(registry: &Registry, metric: &'static str, collector: &C)
where
    C: prometheus::core::Collector + Clone + 'static,
{
    match registry.register(Box::new(collector.clone())) {
        Ok(()) => {}
        Err(prometheus::Error::AlreadyReg) => {
            tracing::warn!(
                target: "metrics",
                metric = metric,
                "metric already registered; keeping the unregistered collector"
            );
        }
        Err(error) => {
            tracing::error!(
                target: "metrics",
                metric = metric,
                error = %error,
                "metric registration rejected; keeping the unregistered collector"
            );
        }
    }
}

/// The `service` constant label every gateway metric carries.
fn service_labels() -> HashMap<String, String> {
    HashMap::from([("service".to_string(), "exchange_gateway".to_string())])
}

/// Normalize a request path for metric labels by replacing identifier-like segments with {id}.
/// This prevents high cardinality from dynamic path elements (UUIDs, numeric IDs).
/// Heuristic: any segment consisting only of alphanumerics, '-' or '_' with length >= 8 is considered an ID.
/// A path segment that is collapsed to `{id}` in the metric label: at least
/// eight ASCII alphanumerics/`-`/`_` (an opaque object id, not a route word).
fn is_metric_id_segment(seg: &str) -> bool {
    seg.len() >= 8
        && seg
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

/// The metric label for a request path: every opaque id segment collapsed to
/// `{id}`, so one series covers every object instead of one per id.
///
/// Returns a borrowed path when nothing collapses (the common case: a route
/// with no id segment), so the per-request label costs no allocation.
fn normalize_path(path: &str) -> std::borrow::Cow<'_, str> {
    if !path.split('/').any(is_metric_id_segment) {
        return std::borrow::Cow::Borrowed(path);
    }
    let mut out = String::with_capacity(path.len());
    for (index, seg) in path.split('/').enumerate() {
        if index > 0 {
            out.push('/');
        }
        if is_metric_id_segment(seg) {
            out.push_str("{id}");
        } else {
            out.push_str(seg);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// HTTP request metrics.
#[derive(Clone)]
pub struct HttpMetrics {
    /// Total requests counter (by method, path, status).
    pub requests_total: CounterVec,
    /// Request latency histogram (by method, path, status).
    pub request_duration_seconds: HistogramVec,
    /// In-flight requests gauge (by method, path).
    pub requests_in_flight: GaugeVec,
    /// Rejected requests counter (by reason, scope).
    pub request_rejections: CounterVec,
}

impl HttpMetrics {
    /// Create a new HttpMetrics instance with the given registry.
    pub fn new(registry: &Registry) -> Result<Self, MetricsError> {
        let requests_total = construct(
            REQUEST_COUNT,
            CounterVec::new(
                Opts::new(REQUEST_COUNT, "Total number of HTTP requests processed")
                    .const_labels(service_labels()),
                &["method", "path", "status"],
            ),
        )?;
        register_metric(registry, REQUEST_COUNT, &requests_total);

        let request_duration_seconds = construct(
            "http_request_duration_seconds",
            HistogramVec::new(
                HistogramOpts::new(
                    "http_request_duration_seconds",
                    "HTTP request duration in seconds",
                )
                .const_labels(service_labels())
                .buckets(REQUEST_LATENCY_BUCKETS.to_vec()),
                &["method", "path", "status"],
            ),
        )?;
        register_metric(
            registry,
            "http_request_duration_seconds",
            &request_duration_seconds,
        );

        let requests_in_flight = construct(
            "http_requests_in_flight",
            GaugeVec::new(
                Opts::new(
                    "http_requests_in_flight",
                    "Current number of in-flight HTTP requests",
                )
                .const_labels(service_labels()),
                &["method", "path"],
            ),
        )?;
        register_metric(registry, "http_requests_in_flight", &requests_in_flight);

        let request_rejections = construct(
            REJECTION_COUNT,
            CounterVec::new(
                Opts::new(
                    REJECTION_COUNT,
                    "Total number of rejected requests (rate limit, etc.)",
                )
                .const_labels(service_labels()),
                &["reason", "scope"],
            ),
        )?;
        register_metric(registry, REJECTION_COUNT, &request_rejections);

        Ok(Self {
            requests_total,
            request_duration_seconds,
            requests_in_flight,
            request_rejections,
        })
    }

    /// Record a request start (increment in-flight gauge).
    pub fn inc_in_flight(&self, method: &str, path: &str) {
        self.requests_in_flight
            .with_label_values(&[method, path])
            .inc();
    }

    /// Record a request end (decrement in-flight gauge and record duration).
    pub fn record_request(&self, method: &str, path: &str, status: StatusCode, elapsed: Duration) {
        // `StatusCode::as_str` is a `&'static str`, so labelling the series
        // with the code allocates nothing.
        let status = status.as_str();
        let elapsed_secs = elapsed.as_secs_f64();
        // Decrement in-flight.
        self.requests_in_flight
            .with_label_values(&[method, path])
            .dec();
        self.requests_total
            .with_label_values(&[method, path, status])
            .inc();
        self.request_duration_seconds
            .with_label_values(&[method, path, status])
            .observe(elapsed_secs);
    }
}

/// Backend health metrics.
#[derive(Clone)]
pub struct BackendMetrics {
    /// Gauge for backend health status (1=healthy, 0=unhealthy).
    pub backend_health: GaugeVec,
    /// Count of credential verifications that resolved to *backend
    /// unavailable*, i.e. the requests answered with a retryable 503 rather
    /// than a 401 (AUDIT.md §17/§18). Labelled by the backend that reported the
    /// outage so a Stalwart flap is distinguishable from a CalDAV-only outage.
    /// PII-free: no username or device label.
    pub auth_backend_unavailable_total: CounterVec,
    /// Count of credential probes refused *without* contacting the backend
    /// because a user's circuit breaker was open (AUDIT.md §18).
    pub auth_circuit_open_total: CounterVec,
}

impl BackendMetrics {
    pub fn new(registry: &Registry) -> Result<Self, MetricsError> {
        let backend_health = construct(
            "backend_health",
            GaugeVec::new(
                Opts::new(
                    "backend_health",
                    "Health status of backends (1=healthy, 0=unhealthy)",
                )
                .const_labels(service_labels()),
                &["backend", "backend_type"],
            ),
        )?;
        register_metric(registry, "backend_health", &backend_health);

        let auth_backend_unavailable_total = construct(
            "auth_backend_unavailable_total",
            CounterVec::new(
                Opts::new(
                    "auth_backend_unavailable_total",
                    "Credential verifications that failed due to an unavailable auth backend",
                )
                .const_labels(service_labels()),
                &["backend"],
            ),
        )?;
        register_metric(
            registry,
            "auth_backend_unavailable_total",
            &auth_backend_unavailable_total,
        );

        let auth_circuit_open_total = construct(
            "auth_circuit_open_total",
            CounterVec::new(
                Opts::new(
                    "auth_circuit_open_total",
                    "Credential probes refused without contacting the backend (open circuit)",
                )
                .const_labels(service_labels()),
                &["backend"],
            ),
        )?;
        register_metric(
            registry,
            "auth_circuit_open_total",
            &auth_circuit_open_total,
        );

        Ok(Self {
            backend_health,
            auth_backend_unavailable_total,
            auth_circuit_open_total,
        })
    }

    /// Set health status for a specific backend.
    pub fn set_backend_health(&self, backend: &str, backend_type: &str, healthy: bool) {
        self.backend_health
            .with_label_values(&[backend, backend_type])
            .set(if healthy { 1.0 } else { 0.0 });
    }

    /// Report a credential verification that hit an unavailable backend.
    pub fn record_auth_backend_unavailable(&self, backend: &str) {
        self.auth_backend_unavailable_total
            .with_label_values(&[backend])
            .inc();
    }

    /// Report a credential probe refused because a circuit was open.
    pub fn record_auth_circuit_open(&self, backend: &str) {
        self.auth_circuit_open_total
            .with_label_values(&[backend])
            .inc();
    }
}

/// Subscriptions and connectivity metrics.
#[derive(Clone)]
pub struct SubscriptionMetrics {
    /// Active subscriptions gauge.
    pub active_subscriptions: Gauge,
    /// Total subscription creations.
    pub subscriptions_created_total: Counter,
    /// Total subscription deletions.
    pub subscriptions_deleted_total: Counter,
    /// Total notifications sent.
    pub notifications_sent_total: Counter,
    /// Subscription duration histogram.
    pub subscription_duration_seconds: Histogram,
}

impl SubscriptionMetrics {
    pub fn new(registry: &Registry) -> Result<Self, MetricsError> {
        let active_subscriptions = construct(
            "active_subscriptions",
            Gauge::with_opts(
                Opts::new(
                    "active_subscriptions",
                    "Number of currently active subscriptions",
                )
                .const_labels(service_labels()),
            ),
        )?;
        register_metric(registry, "active_subscriptions", &active_subscriptions);

        let subscriptions_created_total = construct(
            "subscriptions_created_total",
            Counter::with_opts(
                Opts::new(
                    "subscriptions_created_total",
                    "Total number of subscriptions created",
                )
                .const_labels(service_labels()),
            ),
        )?;
        register_metric(
            registry,
            "subscriptions_created_total",
            &subscriptions_created_total,
        );

        let subscriptions_deleted_total = construct(
            "subscriptions_deleted_total",
            Counter::with_opts(
                Opts::new(
                    "subscriptions_deleted_total",
                    "Total number of subscriptions deleted",
                )
                .const_labels(service_labels()),
            ),
        )?;
        register_metric(
            registry,
            "subscriptions_deleted_total",
            &subscriptions_deleted_total,
        );

        let notifications_sent_total = construct(
            "notifications_sent_total",
            Counter::with_opts(
                Opts::new(
                    "notifications_sent_total",
                    "Total number of notifications sent to subscribers",
                )
                .const_labels(service_labels()),
            ),
        )?;
        register_metric(
            registry,
            "notifications_sent_total",
            &notifications_sent_total,
        );

        let subscription_duration_seconds = construct(
            "subscription_duration_seconds",
            Histogram::with_opts(
                HistogramOpts::new(
                    "subscription_duration_seconds",
                    "Subscription lifetime in seconds",
                )
                .const_labels(service_labels())
                .buckets(REQUEST_LATENCY_BUCKETS.to_vec()),
            ),
        )?;
        register_metric(
            registry,
            "subscription_duration_seconds",
            &subscription_duration_seconds,
        );

        Ok(Self {
            active_subscriptions,
            subscriptions_created_total,
            subscriptions_deleted_total,
            notifications_sent_total,
            subscription_duration_seconds,
        })
    }
}

/// Email and calendar operation metrics.
#[derive(Clone)]
pub struct OperationMetrics {
    /// Total backend API calls (JMAP/CalDAV).
    pub backend_calls_total: CounterVec,
    /// Backend call latency (by operation, backend).
    pub backend_call_duration_seconds: HistogramVec,
    /// Failed backend calls counter.
    pub backend_call_errors_total: CounterVec,
    /// Attachments processed counter.
    pub attachments_processed_total: CounterVec,
    /// Email send operations counter.
    pub email_send_total: CounterVec,
    /// Calendar operation metrics (by type).
    pub calendar_operations_total: CounterVec,
    /// Email operation metrics.
    pub email_operations_total: CounterVec,
}

impl OperationMetrics {
    pub fn new(registry: &Registry) -> Result<Self, MetricsError> {
        let backend_calls_total = construct(
            "backend_calls_total",
            CounterVec::new(
                Opts::new("backend_calls_total", "Total backend API calls made")
                    .const_labels(service_labels()),
                &["operation", "backend"],
            ),
        )?;
        register_metric(registry, "backend_calls_total", &backend_calls_total);

        let backend_call_duration_seconds = construct(
            "backend_call_duration_seconds",
            HistogramVec::new(
                HistogramOpts::new(
                    "backend_call_duration_seconds",
                    "Backend API call duration in seconds",
                )
                .const_labels(service_labels())
                .buckets(REQUEST_LATENCY_BUCKETS.to_vec()),
                &["operation", "backend"],
            ),
        )?;
        register_metric(
            registry,
            "backend_call_duration_seconds",
            &backend_call_duration_seconds,
        );

        let backend_call_errors_total = construct(
            "backend_call_errors_total",
            CounterVec::new(
                Opts::new("backend_call_errors_total", "Total backend API call errors")
                    .const_labels(service_labels()),
                &["operation", "backend", "error_type"],
            ),
        )?;
        register_metric(
            registry,
            "backend_call_errors_total",
            &backend_call_errors_total,
        );

        let attachments_processed_total = construct(
            "attachments_processed_total",
            CounterVec::new(
                Opts::new("attachments_processed_total", "Total attachments processed")
                    .const_labels(service_labels()),
                &["operation"], // create, get, delete
            ),
        )?;
        register_metric(
            registry,
            "attachments_processed_total",
            &attachments_processed_total,
        );

        let email_send_total = construct(
            "email_send_total",
            CounterVec::new(
                Opts::new("email_send_total", "Total email send operations")
                    .const_labels(service_labels()),
                &["method"], // jmap, smtp
            ),
        )?;
        register_metric(registry, "email_send_total", &email_send_total);

        let calendar_operations_total = construct(
            "calendar_operations_total",
            CounterVec::new(
                Opts::new("calendar_operations_total", "Total calendar operations")
                    .const_labels(service_labels()),
                &["operation", "protocol"], // get, query, set, delete, freebusy; jmap, caldav
            ),
        )?;
        register_metric(
            registry,
            "calendar_operations_total",
            &calendar_operations_total,
        );

        let email_operations_total = construct(
            "email_operations_total",
            CounterVec::new(
                Opts::new("email_operations_total", "Total email operations")
                    .const_labels(service_labels()),
                &["operation", "protocol"], // query, get, changes, send, set
            ),
        )?;
        register_metric(registry, "email_operations_total", &email_operations_total);

        Ok(Self {
            backend_calls_total,
            backend_call_duration_seconds,
            backend_call_errors_total,
            attachments_processed_total,
            email_send_total,
            calendar_operations_total,
            email_operations_total,
        })
    }
}

/// Central application metrics container.
///
/// Each group is optional only so a failed initialization can degrade to a
/// no-op handle instead of panicking; the public accessors below are the
/// supported way to record metrics.
#[derive(Clone)]
pub struct AppMetrics {
    http: Option<HttpMetrics>,
    backend: Option<BackendMetrics>,
    subscriptions: Option<SubscriptionMetrics>,
    operations: Option<OperationMetrics>,
}

/// Process-wide metrics. The Prometheus registry is process-global, so every
/// `AppState` must share one `AppMetrics`; a second registration of the same
/// metric names is logged and skipped rather than treated as fatal.
static GLOBAL: LazyLock<Result<Arc<AppMetrics>, MetricsError>> =
    LazyLock::new(|| AppMetrics::new().map(Arc::new));

/// Fallback used only if [`GLOBAL`] could not be built.
static DEGRADED: LazyLock<Arc<AppMetrics>> = LazyLock::new(|| Arc::new(AppMetrics::degraded()));

/// Log the degraded-mode warning at most once.
static DEGRADED_LOG: std::sync::Once = std::sync::Once::new();

/// Initialize the process-wide metric collectors exactly once.
///
/// Called from `main` before any request is served. Returns an error (never
/// panics) if a collector cannot be built; a metric that is already
/// registered is logged and skipped so startup is never aborted by a
/// duplicate or colliding name.
pub fn init_metrics() -> Result<(), MetricsError> {
    match &*GLOBAL {
        Ok(_) => Ok(()),
        Err(error) => Err(error.clone()),
    }
}

/// The shared metrics handle used by every request path.
///
/// Always returns a value: if initialization failed the returned handle is a
/// no-op collector, so a request can never panic because metrics are down.
pub fn app_metrics() -> Arc<AppMetrics> {
    match &*GLOBAL {
        Ok(metrics) => metrics.clone(),
        Err(error) => {
            DEGRADED_LOG.call_once(|| {
                tracing::error!(
                    target: "metrics",
                    error = %error,
                    "metrics initialization failed; serving no-op metrics"
                );
            });
            DEGRADED.clone()
        }
    }
}

impl AppMetrics {
    /// Initialize all metrics with the global registry.
    pub fn new() -> Result<Self, MetricsError> {
        Self::with_registry(&REGISTRY)
    }

    fn with_registry(registry: &Registry) -> Result<Self, MetricsError> {
        Ok(Self {
            http: Some(HttpMetrics::new(registry)?),
            backend: Some(BackendMetrics::new(registry)?),
            subscriptions: Some(SubscriptionMetrics::new(registry)?),
            operations: Some(OperationMetrics::new(registry)?),
        })
    }

    /// A handle whose accessors are all no-ops.
    fn degraded() -> Self {
        Self {
            http: None,
            backend: None,
            subscriptions: None,
            operations: None,
        }
    }

    /// Access the subscription metric group, if it was initialized.
    pub fn subscriptions(&self) -> Option<&SubscriptionMetrics> {
        self.subscriptions.as_ref()
    }

    /// Access the operation metric group, if it was initialized.
    pub fn operations(&self) -> Option<&OperationMetrics> {
        self.operations.as_ref()
    }

    /// Increment the in-flight request gauge.
    pub fn inc_in_flight(&self, method: &str, path: &str) {
        if let Some(http) = &self.http {
            http.inc_in_flight(method, path);
        }
    }

    /// Record a completed request.
    pub fn record_request(&self, method: &str, path: &str, status: StatusCode, elapsed: Duration) {
        if let Some(http) = &self.http {
            http.record_request(method, path, status, elapsed);
        }
    }

    /// Record a rejected request.
    pub fn record_rejection(&self, reason: &str, scope: &str) {
        if let Some(http) = &self.http {
            http.request_rejections
                .with_label_values(&[reason, scope])
                .inc();
        }
    }

    /// Report a credential verification that hit an unavailable backend.
    pub fn record_auth_backend_unavailable(&self, backend: &str) {
        if let Some(metrics) = &self.backend {
            metrics.record_auth_backend_unavailable(backend);
        }
    }

    /// Report a credential probe refused because a circuit was open.
    pub fn record_auth_circuit_open(&self, backend: &str) {
        if let Some(metrics) = &self.backend {
            metrics.record_auth_circuit_open(backend);
        }
    }
}

/// Axum middleware that records request metrics and applies rate limiting.
pub async fn record_http(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let method = req.method().clone();
    // `Uri` holds its path in a refcounted `Bytes`, so cloning it is a
    // reference bump, not a copy: the label can then borrow it across
    // `next.run(req)` without an owned path string per request.
    let uri = req.uri().clone();
    let normalized_path = normalize_path(uri.path());

    // Increment in-flight gauge
    state
        .metrics
        .inc_in_flight(method.as_str(), &normalized_path);

    let start = Instant::now();
    let response = next.run(req).await;
    let duration = start.elapsed();

    // Record metrics
    let status = response.status();
    state
        .metrics
        .record_request(method.as_str(), &normalized_path, status, duration);

    response
}

#[cfg(test)]
mod metrics_tests;
