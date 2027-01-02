//! Saturn only (not in Plane): optional tracing export and browser error reporting. Everything here is off
//! unless configured: `OTEL_EXPORTER_OTLP_ENDPOINT` for server spans, `FARO_URL` for the apps.

use axum::{
    Json, Router,
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
    routing::get,
};
use opentelemetry::{KeyValue, propagation::TextMapPropagator, trace::TracerProvider};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::{Resource, propagation::TraceContextPropagator, trace::SdkTracerProvider};
use serde_json::{Value, json};
use tracing::{Instrument, field::Empty};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{Layer, filter::filter_fn, registry::LookupSpan};

use crate::common::AppState;

/// Only spans with this target are exported, so log events and other spans never leave the process.
/// The log layer turns it off.
pub const TARGET: &str = "saturn_otel";

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn browser_config(faro_url: Option<String>, environment: Option<String>, version: Option<String>) -> Value {
    let set = |v: Option<String>| v.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let version = set(version).unwrap_or_else(|| env!("CARGO_PKG_VERSION").into());
    json!({
        "faro_url": set(faro_url),
        "environment": set(environment).unwrap_or_else(|| "production".into()),
        "version": version.trim_start_matches('v'),
    })
}

/// What the React apps need to decide whether to report anything.
pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/instances/telemetry/",
        get(|| async {
            Json(browser_config(
                var("FARO_URL"),
                var("SATURN_ENVIRONMENT"),
                var("APP_VERSION"),
            ))
        }),
    )
}

/// `None` unless `OTEL_EXPORTER_OTLP_ENDPOINT` is set. Export is OTLP over plain HTTP (protobuf), batched on its
/// own thread: a full queue drops spans, so requests never wait for the collector.
pub fn provider() -> anyhow::Result<Option<SdkTracerProvider>> {
    if var("OTEL_EXPORTER_OTLP_ENDPOINT").is_none() {
        return Ok(None);
    }
    let mut resource = Resource::builder();
    if var("OTEL_SERVICE_NAME").is_none() {
        resource = resource.with_service_name("saturn");
    }
    let config = browser_config(None, None, var("APP_VERSION"));
    let version = config["version"].as_str().unwrap_or_default().to_owned();
    resource = resource.with_attribute(KeyValue::new("service.version", version));
    if let Some(environment) = var("SATURN_ENVIRONMENT") {
        resource = resource.with_attribute(KeyValue::new("deployment.environment.name", environment));
    }
    Ok(Some(
        SdkTracerProvider::builder()
            .with_batch_exporter(exporter(None)?)
            .with_resource(resource.build())
            .build(),
    ))
}

/// `endpoint` overrides the environment in tests.
fn exporter(endpoint: Option<&str>) -> anyhow::Result<SpanExporter> {
    let mut builder = SpanExporter::builder().with_http();
    if let Some(endpoint) = endpoint {
        builder = builder.with_endpoint(endpoint);
    }
    Ok(builder.build()?)
}

pub fn layer<S>(provider: &SdkTracerProvider) -> impl Layer<S> + use<S>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    tracing_opentelemetry::layer()
        .with_tracer(provider.tracer("saturn"))
        .with_location(false)
        .with_threads(false)
        .with_target(false)
        .with_filter(filter_fn(|meta| meta.target() == TARGET))
}

/// One server span per request, joined to the caller's `traceparent`. It carries the method, the route
/// template and the status only: paths hold reset tokens and queries hold search terms.
pub async fn trace_requests(req: Request, next: Next) -> Response {
    let route = req.extensions().get::<MatchedPath>().map(|p| p.as_str().to_owned());
    if matches!(route.as_deref(), Some("/health" | "/ready")) {
        return next.run(req).await;
    }
    let method = req.method().as_str();
    let name = match &route {
        Some(route) => format!("{method} {route}"),
        None => method.to_owned(),
    };
    let span = tracing::info_span!(
        target: TARGET,
        "request",
        otel.name = name,
        otel.kind = "server",
        otel.status_code = Empty,
        http.request.method = method,
        http.route = route,
        http.response.status_code = Empty,
    );
    // Fails only when no exporter is listening.
    let _ = span.set_parent(TraceContextPropagator::new().extract(&HeaderExtractor(req.headers())));
    let res = next.run(req).instrument(span.clone()).await;
    span.record("http.response.status_code", res.status().as_u16());
    if res.status().is_server_error() {
        span.record("otel.status_code", "ERROR");
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::StatusCode, middleware, routing::get};
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};
    use serde_json::json;
    use std::time::{Duration, Instant};
    use tower::ServiceExt;
    use tracing_subscriber::layer::SubscriberExt;

    fn app() -> Router {
        Router::new()
            .route(
                "/api/x/{token}/",
                get(|| async {
                    tracing::error!("secret-in-log");
                    "ok"
                }),
            )
            .route("/boom/", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }))
            .route("/health", get(|| async { "ok" }))
            .layer(middleware::from_fn(trace_requests))
    }

    async fn call(uri: &str) {
        let req = Request::builder()
            .uri(uri)
            .header("traceparent", "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
            .header("cookie", "session-id=secret-cookie")
            .body(Body::empty())
            .unwrap();
        app().oneshot(req).await.unwrap();
    }

    async fn spans(uris: &[&str]) -> Vec<SpanData> {
        let memory = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(memory.clone())
            .build();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer(&provider)));
        for uri in uris {
            call(uri).await;
        }
        memory.get_finished_spans().unwrap()
    }

    #[test]
    fn browser_reporting_is_off_by_default() {
        assert_eq!(browser_config(None, None, None)["faro_url"], Value::Null);
        assert_eq!(browser_config(Some("  ".into()), None, None)["faro_url"], Value::Null);
        assert_eq!(
            browser_config(
                Some("/faro/collect".into()),
                Some("staging".into()),
                Some("v9.0.0".into())
            ),
            json!({"faro_url": "/faro/collect", "environment": "staging", "version": "9.0.0"})
        );
        let defaults = browser_config(None, None, None);
        assert_eq!(defaults["environment"], "production");
        assert_eq!(defaults["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn span_joins_browser_trace_and_carries_no_request_data() {
        let spans = spans(&["/api/x/secret-token/?search=secret-query"]).await;
        assert_eq!(spans.len(), 1);
        let s = &spans[0];
        assert_eq!(s.name, "GET /api/x/{token}/");
        assert_eq!(
            s.span_context.trace_id().to_string(),
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(s.parent_span_id.to_string(), "00f067aa0ba902b7");
        let dump = format!("{s:?}");
        assert!(!dump.contains("secret"), "{dump}");
        assert!(dump.contains("http.response.status_code"), "{dump}");
    }

    #[tokio::test]
    async fn server_errors_mark_the_span_and_health_checks_are_not_traced() {
        let spans = spans(&["/health", "/boom/"]).await;
        assert_eq!(spans.len(), 1);
        assert!(matches!(spans[0].status, opentelemetry::trace::Status::Error { .. }));
    }

    #[tokio::test]
    async fn a_hung_collector_never_slows_requests() {
        // Accepts connections into the backlog and never answers.
        let blackhole = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/traces", blackhole.local_addr().unwrap());
        let provider = SdkTracerProvider::builder()
            .with_batch_exporter(exporter(Some(&url)).unwrap())
            .build();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer(&provider)));
        let start = Instant::now();
        for _ in 0..5000 {
            call("/api/x/t/").await;
        }
        // 5000 spans overflow the export queue: they must be dropped, not waited for.
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
        // Leaked so the test does not wait on the exporter's own timeout.
        std::mem::forget(provider);
    }
}
