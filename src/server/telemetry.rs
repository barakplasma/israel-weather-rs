//! Logging and tracing for `weather serve`. Everything leaves through the Sentry SDK to
//! Rustrak (see `error_reporting`): spans become transactions, events become logs,
//! breadcrumbs and issues. This module only builds the `tracing` subscriber and the
//! per-request span.

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use tracing::{Instrument, field::Empty};
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, filter::filter_fn};

/// Target of the per-request spans: sent to Rustrak, but not printed by the stderr logger.
const HTTP_TARGET: &str = "http_request";

/// Installs the global logger. `error_reporting` adds the Sentry layers.
pub fn init(default_filter: &str, error_reporting: bool) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let fmt = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_span_events(FmtSpan::CLOSE)
        .json()
        .with_filter(filter_fn(|m| m.target() != HTTP_TARGET));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(fmt)
        .with(error_reporting.then(super::error_reporting::layer))
        .try_init();
}

/// Route-layer middleware: one transaction per request, named by the route pattern and
/// continuing the caller's `sentry-trace`. Probes are skipped. The query string is never
/// recorded.
pub async fn http(path: MatchedPath, req: Request, next: Next) -> Response {
    let route = path.as_str().to_owned();
    if route == "/healthz" {
        return next.run(req).await;
    }
    let method = req.method().as_str().to_owned();
    let trace = req
        .headers()
        .get("sentry-trace")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let span = tracing::info_span!(
        target: HTTP_TARGET,
        "request",
        sentry.name = %format!("{method} {route}"),
        sentry.op = "http.server",
        sentry.trace = %trace,
        http.request.method = %method,
        http.route = %route,
        url.path = %req.uri().path(),
        http.response.status_code = Empty,
    );
    let response = next.run(req).instrument(span.clone()).await;
    span.record("http.response.status_code", response.status().as_u16());
    response
}
