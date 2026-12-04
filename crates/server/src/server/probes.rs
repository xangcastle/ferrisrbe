//! Prometheus metrics and the Kubernetes probes of the whole server.
//!
//! `/healthz` (liveness) and `/readyz` (readiness) are distinct: the process
//! is live as soon as it serves HTTP, and ready only once every store has
//! rebuilt its in-memory state from the PVC.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

use rbe_core::readiness::Readiness;
use rbe_metrics::Metrics;

pub fn router(metrics: Arc<Metrics>, readiness: Arc<Readiness>) -> Router {
    Router::new()
        .route("/metrics", get(metrics_handler).with_state(metrics))
        .route("/healthz", get(health_handler))
        .route("/readyz", get(ready_handler).with_state(readiness))
}

async fn metrics_handler(State(metrics): State<Arc<Metrics>>) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4"),
        )],
        metrics.gather(),
    )
        .into_response()
}

/// Liveness: the process is running and the router is wired.
async fn health_handler() -> Response {
    (StatusCode::OK, "ok").into_response()
}

/// Readiness: `200` once every startup gate in `readiness` has cleared, `503`
/// naming the pending gates until then.
///
/// The proxy's sweep is one of those gates, registered and cleared by the
/// server like the CAS, action cache and BES warm-ups. Serving the proxy
/// before its sweep would report misses for artifacts already on disk and
/// re-fetch every one.
async fn ready_handler(State(readiness): State<Arc<Readiness>>) -> Response {
    let pending = readiness.pending();
    if pending.is_empty() {
        (StatusCode::OK, "ready").into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("warming up: {}", pending.join(", ")),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    async fn get(readiness: Arc<Readiness>, path: &str) -> (StatusCode, Option<String>, String) {
        let response = router(Arc::new(Metrics::new()), readiness)
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|value| value.to_str().unwrap().to_string());
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            content_type,
            String::from_utf8(body.to_vec()).unwrap(),
        )
    }

    #[tokio::test]
    async fn readiness_names_the_gates_still_open() {
        let readiness = Arc::new(Readiness::new());
        readiness.gate("proxy");
        readiness.gate("bes");
        let (status, _, body) = get(readiness.clone(), "/readyz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, "warming up: bes, proxy");

        readiness.clear("bes");
        readiness.clear("proxy");
        let (status, _, body) = get(readiness, "/readyz").await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "ready"));
    }

    #[tokio::test]
    async fn liveness_does_not_wait_for_the_gates() {
        let readiness = Arc::new(Readiness::new());
        readiness.gate("bes");
        let (status, _, body) = get(readiness, "/healthz").await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "ok"));
    }

    #[tokio::test]
    async fn metrics_endpoint_renders_prometheus_text() {
        let (status, content_type, body) = get(Arc::new(Readiness::new()), "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("text/plain; version=0.0.4"));
        assert!(body.contains("# TYPE rbe_"), "{body}");
    }
}
