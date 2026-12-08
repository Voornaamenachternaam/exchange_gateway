use super::{
    AppMetrics, Duration, HashMap, HttpMetrics, MetricsError, REGISTRY, REQUEST_COUNT,
    REQUEST_LATENCY_BUCKETS, StatusCode, app_metrics, construct, init_metrics, normalize_path,
    service_labels,
};
use prometheus::{
    Counter, CounterVec, Gauge, GaugeVec, Histogram, HistogramOpts, HistogramVec, Opts, Registry,
};
use std::borrow::Cow;
use std::sync::Arc;

fn duplicate_requests_total() -> CounterVec {
    CounterVec::new(
        Opts::new(REQUEST_COUNT, "Total number of HTTP requests processed")
            .const_labels(service_labels()),
        &["method", "path", "status"],
    )
    .expect("build a duplicate of the requests counter")
}

fn collision_labels() -> HashMap<String, String> {
    HashMap::from([("service".to_string(), "collision".to_string())])
}

fn pre_register_counter_vec(registry: &Registry, name: &str, labels: &[&str]) {
    let metric = CounterVec::new(
        Opts::new(name, "collision help").const_labels(collision_labels()),
        labels,
    )
    .expect("build a colliding counter vec");
    registry
        .register(Box::new(metric))
        .expect("pre-register the colliding counter vec");
}

fn pre_register_gauge_vec(registry: &Registry, name: &str, labels: &[&str]) {
    let metric = GaugeVec::new(
        Opts::new(name, "collision help").const_labels(collision_labels()),
        labels,
    )
    .expect("build a colliding gauge vec");
    registry
        .register(Box::new(metric))
        .expect("pre-register the colliding gauge vec");
}

fn pre_register_histogram_vec(registry: &Registry, name: &str, labels: &[&str]) {
    let metric = HistogramVec::new(
        HistogramOpts::new(name, "collision help")
            .const_labels(collision_labels())
            .buckets(REQUEST_LATENCY_BUCKETS.to_vec()),
        labels,
    )
    .expect("build a colliding histogram vec");
    registry
        .register(Box::new(metric))
        .expect("pre-register the colliding histogram vec");
}

fn pre_register_counter(registry: &Registry, name: &str) {
    let metric =
        Counter::with_opts(Opts::new(name, "collision help").const_labels(collision_labels()))
            .expect("build a colliding counter");
    registry
        .register(Box::new(metric))
        .expect("pre-register the colliding counter");
}

fn pre_register_gauge(registry: &Registry, name: &str) {
    let metric =
        Gauge::with_opts(Opts::new(name, "collision help").const_labels(collision_labels()))
            .expect("build a colliding gauge");
    registry
        .register(Box::new(metric))
        .expect("pre-register the colliding gauge");
}

fn pre_register_histogram(registry: &Registry, name: &str) {
    let metric = Histogram::with_opts(
        HistogramOpts::new(name, "collision help")
            .const_labels(collision_labels())
            .buckets(REQUEST_LATENCY_BUCKETS.to_vec()),
    )
    .expect("build a colliding histogram");
    registry
        .register(Box::new(metric))
        .expect("pre-register the colliding histogram");
}

/// Register a clone of an already-built collector and require `AlreadyReg`,
/// proving the collector is present in the registry.
fn assert_registered<C>(registry: &Registry, collector: &C)
where
    C: prometheus::core::Collector + Clone + 'static,
{
    assert!(
        matches!(
            registry.register(Box::new(collector.clone())),
            Err(prometheus::Error::AlreadyReg)
        ),
        "collector must already be registered"
    );
}

fn counter_value(vec: &CounterVec, labels: &[&str]) -> f64 {
    vec.get_metric_with_label_values(labels)
        .expect("counter series")
        .get()
}

fn gauge_value(vec: &GaugeVec, labels: &[&str]) -> f64 {
    vec.get_metric_with_label_values(labels)
        .expect("gauge series")
        .get()
}

/// Read a counter value back through `Registry::gather`, i.e. from the
/// collector that was actually registered (not merely the handle we hold).
fn gathered_counter_value(registry: &Registry, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
    let family = registry
        .gather()
        .into_iter()
        .find(|family| family.name() == name)?;
    let metric = family.get_metric().iter().find(|metric| {
        labels.iter().all(|(key, value)| {
            metric
                .get_label()
                .iter()
                .any(|pair| pair.name() == *key && pair.value() == *value)
        })
    })?;
    Some(metric.get_counter().value())
}

/// P2-5: the metric label must collapse exactly the segments the previous
/// implementation collapsed (an opaque id is 8+ ASCII alphanumerics/`-`/
/// `_`), and a path with nothing to collapse must come back BORROWED so the
/// per-request label costs no allocation.
#[test]
fn normalize_path_collapses_ids_and_borrows_plain_routes() {
    for route in [
        "/EWS/Exchange.asmx",
        "/health/live",
        "/health/ready",
        "/metrics",
        "/",
        "",
    ] {
        assert!(
            matches!(normalize_path(route), Cow::Borrowed(_)),
            "a route without an id segment must borrow: {route}"
        );
        assert_eq!(normalize_path(route).as_ref(), route);
    }

    // Exactly the old rule: 8+ characters, all ASCII alphanumeric/`-`/`_`.
    for (path, label) in [
        ("/ews/abc123", "/ews/abc123"),     // 6 chars: a route word
        ("/ews/abcdefgh", "/ews/{id}"),     // 8 chars: an id
        ("/ews/abc-def_gh", "/ews/{id}"),   // 11 valid chars
        ("/ews/abcdefg.", "/ews/abcdefg."), // '.' disqualifies
        ("/ews/abcdefgh/", "/ews/{id}/"),   // trailing empty segment
        ("//x//abcdefgh/", "//x//{id}/"),   // interior empties preserved
        ("/ews/ünïcödéé", "/ews/ünïcödéé"), // non-ASCII is never an id
        ("/ews/12345678", "/ews/{id}"),     // digits are ids too
        // The rule has always been "any 8+ character segment", route words
        // included: the EAS collection label is `{id}` today and stays so.
        ("/Microsoft-Server-ActiveSync", "/{id}"),
    ] {
        assert_eq!(normalize_path(path).as_ref(), label, "for {path}");
    }
}

/// P0 (metrics): a duplicate registration must be skipped, not panic.
///
/// The old `HttpMetrics::new` called `registry.register(..).unwrap()`, so a
/// metric name that was already registered aborted startup. Building against
/// a registry that already holds the identical descriptor must succeed and
/// leave a usable collector behind.
#[test]
fn http_metrics_tolerate_an_identical_pre_registered_metric() {
    let registry = Registry::new();
    registry
        .register(Box::new(duplicate_requests_total()))
        .expect("pre-register the duplicate");

    let metrics = HttpMetrics::new(&registry)
        .expect("a duplicate metric must be skipped, not abort construction");
    metrics.record_request("GET", "/", StatusCode::OK, Duration::from_millis(1));
}

/// P0 (metrics): a same-name descriptor *collision* (different help/labels,
/// different const-label value so the registry reaches the consistency
/// check) must also be skipped rather than aborting startup.
#[test]
fn http_metrics_tolerate_a_colliding_pre_registered_metric() {
    let registry = Registry::new();
    let colliding = CounterVec::new(
        Opts::new(REQUEST_COUNT, "a different help string").const_labels(HashMap::from([(
            "service".to_string(),
            "another_service".to_string(),
        )])),
        &["different_label"],
    )
    .expect("build a colliding descriptor");
    registry
        .register(Box::new(colliding))
        .expect("pre-register the collision");

    let metrics = HttpMetrics::new(&registry)
        .expect("a descriptor collision must be skipped, not abort construction");
    metrics.record_request("GET", "/", StatusCode::OK, Duration::from_millis(1));
}

/// P0 (metrics): EXHAUSTIVE collision matrix. Every metric name the gateway
/// registers is pre-registered with a colliding descriptor; the whole
/// `AppMetrics` build must still succeed and keep every group populated.
#[test]
fn every_metric_name_tolerates_colliding_pre_registration() {
    let registry = Registry::new();
    pre_register_counter_vec(
        &registry,
        "http_requests_total",
        &["method", "path", "status"],
    );
    pre_register_histogram_vec(
        &registry,
        "http_request_duration_seconds",
        &["method", "path", "status"],
    );
    pre_register_gauge_vec(&registry, "http_requests_in_flight", &["method", "path"]);
    pre_register_counter_vec(
        &registry,
        "http_request_rejections_total",
        &["reason", "scope"],
    );
    pre_register_gauge_vec(&registry, "backend_health", &["backend", "backend_type"]);
    pre_register_counter_vec(&registry, "auth_backend_unavailable_total", &["backend"]);
    pre_register_counter_vec(&registry, "auth_circuit_open_total", &["backend"]);
    pre_register_gauge(&registry, "active_subscriptions");
    pre_register_counter(&registry, "subscriptions_created_total");
    pre_register_counter(&registry, "subscriptions_deleted_total");
    pre_register_counter(&registry, "notifications_sent_total");
    pre_register_histogram(&registry, "subscription_duration_seconds");
    pre_register_counter_vec(&registry, "backend_calls_total", &["operation", "backend"]);
    pre_register_histogram_vec(
        &registry,
        "backend_call_duration_seconds",
        &["operation", "backend"],
    );
    pre_register_counter_vec(
        &registry,
        "backend_call_errors_total",
        &["operation", "backend", "error_type"],
    );
    pre_register_counter_vec(&registry, "attachments_processed_total", &["operation"]);
    pre_register_counter_vec(&registry, "email_send_total", &["method"]);
    pre_register_counter_vec(
        &registry,
        "calendar_operations_total",
        &["operation", "protocol"],
    );
    pre_register_counter_vec(
        &registry,
        "email_operations_total",
        &["operation", "protocol"],
    );

    let metrics = AppMetrics::with_registry(&registry)
        .expect("every colliding metric must be skipped, not abort construction");
    assert!(metrics.http.is_some(), "http group must be populated");
    assert!(metrics.backend.is_some(), "backend group must be populated");
    assert!(
        metrics.subscriptions().is_some(),
        "subscriptions group must be populated"
    );
    assert!(
        metrics.operations().is_some(),
        "operations group must be populated"
    );
}

/// P0 (metrics): building the whole metric set twice against one registry is
/// the exact duplicate scenario that used to panic on the first `unwrap`.
#[test]
fn app_metrics_can_be_constructed_twice_against_one_registry() {
    let registry = Registry::new();
    let first = AppMetrics::with_registry(&registry).expect("first build");
    let second = AppMetrics::with_registry(&registry)
        .expect("a second build must tolerate already-registered metrics");

    first.record_request("GET", "/", StatusCode::OK, Duration::from_millis(1));
    second.record_request("GET", "/", StatusCode::OK, Duration::from_millis(1));
}

/// P0 (metrics): a normal build must actually register every metric; a clone
/// of each collector re-registered against the same registry must answer
/// `AlreadyReg` (proof the first registration succeeded, not silently
/// skipped).
#[test]
fn normal_construction_registers_every_metric() {
    let registry = Registry::new();
    let metrics = AppMetrics::with_registry(&registry).expect("build");

    let http = metrics.http.as_ref().expect("http group");
    assert_registered(&registry, &http.requests_total);
    assert_registered(&registry, &http.request_duration_seconds);
    assert_registered(&registry, &http.requests_in_flight);
    assert_registered(&registry, &http.request_rejections);

    let backend = metrics.backend.as_ref().expect("backend group");
    assert_registered(&registry, &backend.backend_health);
    assert_registered(&registry, &backend.auth_backend_unavailable_total);
    assert_registered(&registry, &backend.auth_circuit_open_total);

    let subscriptions = metrics.subscriptions().expect("subscriptions group");
    assert_registered(&registry, &subscriptions.active_subscriptions);
    assert_registered(&registry, &subscriptions.subscriptions_created_total);
    assert_registered(&registry, &subscriptions.subscriptions_deleted_total);
    assert_registered(&registry, &subscriptions.notifications_sent_total);
    assert_registered(&registry, &subscriptions.subscription_duration_seconds);

    let operations = metrics.operations().expect("operations group");
    assert_registered(&registry, &operations.backend_calls_total);
    assert_registered(&registry, &operations.backend_call_duration_seconds);
    assert_registered(&registry, &operations.backend_call_errors_total);
    assert_registered(&registry, &operations.attachments_processed_total);
    assert_registered(&registry, &operations.email_send_total);
    assert_registered(&registry, &operations.calendar_operations_total);
    assert_registered(&registry, &operations.email_operations_total);
}

/// P0 (metrics): the accessors still record into the real Prometheus series.
#[test]
fn record_request_updates_the_registered_series() {
    let registry = Registry::new();
    let metrics = AppMetrics::with_registry(&registry).expect("build");

    metrics.inc_in_flight("GET", "/x");
    let http = metrics.http.as_ref().expect("http group");
    assert_eq!(gauge_value(&http.requests_in_flight, &["GET", "/x"]), 1.0);

    metrics.record_request("GET", "/x", StatusCode::OK, Duration::from_millis(5));
    assert_eq!(gauge_value(&http.requests_in_flight, &["GET", "/x"]), 0.0);
    assert_eq!(
        counter_value(&http.requests_total, &["GET", "/x", "200"]),
        1.0
    );
    let histogram = http
        .request_duration_seconds
        .get_metric_with_label_values(&["GET", "/x", "200"])
        .expect("histogram series");
    assert_eq!(histogram.get_sample_count(), 1);

    // The registered clone must observe the recording (shared collector state).
    assert_eq!(
        gathered_counter_value(
            &registry,
            "http_requests_total",
            &[
                ("service", "exchange_gateway"),
                ("method", "GET"),
                ("path", "/x"),
                ("status", "200"),
            ],
        ),
        Some(1.0)
    );
}

/// P0 (metrics): rejection and auth metrics are wired to their series.
#[test]
fn record_rejection_and_auth_metrics_update_series() {
    let registry = Registry::new();
    let metrics = AppMetrics::with_registry(&registry).expect("build");

    metrics.record_rejection("rate_limit", "test");
    let http = metrics.http.as_ref().expect("http group");
    assert_eq!(
        counter_value(&http.request_rejections, &["rate_limit", "test"]),
        1.0
    );

    metrics.record_auth_backend_unavailable("jmap");
    metrics.record_auth_circuit_open("jmap");
    let backend = metrics.backend.as_ref().expect("backend group");
    assert_eq!(
        counter_value(&backend.auth_backend_unavailable_total, &["jmap"]),
        1.0
    );
    assert_eq!(
        counter_value(&backend.auth_circuit_open_total, &["jmap"]),
        1.0
    );
}

/// P0 (metrics): concurrent builds against one registry must all succeed and
/// never panic (the registry lock plus the `AlreadyReg` skip make this safe).
#[test]
fn concurrent_construction_is_panic_free() {
    let registry = Arc::new(Registry::new());
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let registry = registry.clone();
            std::thread::spawn(move || AppMetrics::with_registry(&registry).is_ok())
        })
        .collect();
    for handle in handles {
        assert!(
            handle.join().expect("constructor thread"),
            "build must succeed"
        );
    }
}

/// P0 (metrics): the degraded fallback must never panic; every accessor is a
/// no-op when a metric group could not be built.
#[test]
fn degraded_metrics_are_no_ops() {
    let metrics = AppMetrics::degraded();
    metrics.inc_in_flight("GET", "/");
    metrics.record_request("GET", "/", StatusCode::OK, Duration::from_millis(1));
    metrics.record_rejection("rate_limit", "test");
    metrics.record_auth_backend_unavailable("jmap");
    metrics.record_auth_circuit_open("jmap");
    assert!(metrics.subscriptions().is_none());
    assert!(metrics.operations().is_none());
}

/// P0 (metrics): an invalid descriptor is returned as a typed error, never a
/// panic, so `main` can refuse to start cleanly.
#[test]
fn constructor_error_is_propagated_not_panicked() {
    let built = construct::<CounterVec>(
        "invalid_metric",
        CounterVec::new(Opts::new("not a valid metric name", "help"), &["x"]),
    );
    assert!(built.is_err());
    if let Err(error) = built {
        assert!(matches!(
            error,
            MetricsError::Construct {
                metric: "invalid_metric",
                ..
            }
        ));
        assert!(error.to_string().contains("invalid_metric"));
    }
}

/// P0 (metrics): explicit startup initialization is idempotent and returns a
/// result instead of panicking. Readiness is independent of metrics, so a
/// successfully initialized (or skipped) metrics subsystem never blocks it.
#[test]
fn init_metrics_is_idempotent_and_never_panics() {
    assert!(init_metrics().is_ok());
    assert!(init_metrics().is_ok());
    let first = app_metrics();
    let second = app_metrics();
    assert!(Arc::ptr_eq(&first, &second), "the handle must be cached");
    assert!(
        first.http.is_some(),
        "a healthy init must populate every group"
    );
    assert!(first.backend.is_some());
    assert!(first.subscriptions().is_some());
    assert!(first.operations().is_some());
    assert!(
        !REGISTRY.gather().is_empty(),
        "the global registry must export the gateway metrics"
    );
}
