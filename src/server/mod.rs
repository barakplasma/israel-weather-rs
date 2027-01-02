//! `weather serve`: an HTTP server that refreshes the IMS forecast on a cron schedule and serves
//! - an Open-Meteo compatible `/v1/forecast` and geocoding `/v1/search`,
//! - a MET Norway (api.met.no) compatible `/weatherapi/locationforecast/2.0/{compact,complete}`,
//! - IMS-only extras at `/api/ims` and server status at `/api/status`,
//! - an MCP server for AI agents at `/mcp` (see [`mcp`]),
//! - an embedded web UI at `/`.
//!
//! Response types live in the `weather-api` crate, shared with the web UI.

mod api;
pub mod codes;
pub mod docs;
pub mod error_reporting;
mod ims_website;
pub mod mcp;
mod metno;
mod openapi;
mod openmeteo;
mod stats;
pub mod telemetry;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::{Arc, RwLock};

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Asia::Jerusalem;
use cron::Schedule;
use serde_json::json;
use tracing::{error, info, warn};
use weather_api::status::{Refresh, SourceResult};

use crate::hourly::{HourlyPoint, expand_hourly, merge_hourly};
use crate::ims_json::{self, CountryForecast, DailySummary, FullForecast, LocationRegion, Warning};
use crate::ims_structs::{Location, LocationForecasts};

/// Default refresh schedule: every hour at minute 7, Israel time.
pub const DEFAULT_SCHEDULE: &str = "0 7 * * * *";

/// Requests further than this from any IMS location are rejected rather than silently
/// answered with a far-away forecast.
const MAX_DISTANCE_KM: f64 = 100.0;

/// Hard floor between real IMS bulk downloads (XML + JSON feeds). Enforced inside
/// [`refresh`], so no schedule, page load or config value can go faster.
const MIN_UPSTREAM_INTERVAL: chrono::Duration = chrono::Duration::minutes(5);
/// Failed downloads back off exponentially (10, 20, 40 min) up to this.
const MAX_UPSTREAM_BACKOFF: chrono::Duration = chrono::Duration::minutes(60);

/// When IMS may next be called, and how many downloads in a row had a failing source.
#[derive(Default)]
struct UpstreamGate {
    not_before: Option<DateTime<Utc>>,
    failures: u32,
}

pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Data from the IMS website's JSON endpoints ([`crate::ims_json`]). Each part is optional,
/// and a part whose refresh fails keeps its previous value.
#[derive(Clone, Default)]
pub struct Extras {
    pub full: Option<Arc<FullForecast>>,
    pub warnings: Option<Arc<Vec<Warning>>>,
    pub regions: Option<Arc<HashMap<i16, LocationRegion>>>,
    /// When `full` was last downloaded successfully.
    pub full_fetched_at: Option<DateTime<Utc>>,
}

/// One refresh worth of forecast data.
pub struct Snapshot {
    /// The XML forecast: location metadata and 6-hourly samples.
    pub data: LocationForecasts,
    /// Hourly rows for each location, parallel to `data.location`: IMS hourly JSON where
    /// available, otherwise interpolated from the XML samples.
    pub hourly: Vec<Vec<HourlyPoint>>,
    pub extras: Extras,
    pub fetched_at: DateTime<Utc>,
}

impl Snapshot {
    pub fn new(data: LocationForecasts, fetched_at: DateTime<Utc>) -> Self {
        Self::with_extras(data, fetched_at, Extras::default())
    }

    pub fn with_extras(data: LocationForecasts, fetched_at: DateTime<Utc>, extras: Extras) -> Self {
        let hourly = data
            .location
            .iter()
            .map(|l| {
                let base = expand_hourly(&l.location_data.forecast);
                match extras
                    .full
                    .as_ref()
                    .and_then(|f| f.locations.get(&l.location_meta_data.location_id))
                {
                    Some(json) => merge_hourly(base, &json.hourly),
                    None => base,
                }
            })
            .collect();
        Self {
            data,
            hourly,
            extras,
            fetched_at,
        }
    }

    fn daily(&self, lid: i16) -> &[DailySummary] {
        self.extras
            .full
            .as_ref()
            .and_then(|f| f.locations.get(&lid))
            .map_or(&[], |l| &l.daily)
    }

    /// General-public warnings for the location that haven't expired by `now`.
    pub fn warnings_for(&self, lid: i16, now: DateTime<Utc>) -> Vec<&Warning> {
        let (Some(warnings), Some(region)) = (
            self.extras.warnings.as_ref(),
            self.extras.regions.as_ref().and_then(|r| r.get(&lid)),
        ) else {
            return vec![];
        };
        warnings
            .iter()
            .filter(|w| w.is_current_or_upcoming(now) && w.applies_to(region))
            .collect()
    }

    /// The written country forecast for `date`, or the closest earlier one.
    pub fn country_forecast(&self, date: NaiveDate) -> Option<&CountryForecast> {
        let country = &self.extras.full.as_ref()?.country;
        country
            .iter()
            .rev()
            .find(|c| c.date <= date)
            .or(country.first())
    }
}

#[derive(Clone)]
pub struct AppState {
    snapshot: Arc<RwLock<Option<Arc<Snapshot>>>>,
    next_refresh: Arc<RwLock<Option<DateTime<Utc>>>>,
    schedule: Arc<str>,
    clock: Clock,
    stats: Arc<stats::Stats>,
    website: ims_website::WebsiteCache,
    observations: Arc<crate::observations::ObservationStore>,
    /// Page loads refresh the forecast when the last attempt is older than this
    /// (`Duration::zero()` disables that).
    max_age: chrono::Duration,
    refresh_opts: RefreshOptions,
    last_attempt: Arc<RwLock<Option<DateTime<Utc>>>>,
    /// Held for the whole of [`refresh`]: only one refresh runs at a time, whether it came
    /// from the cron schedule or a page load.
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    upstream: Arc<std::sync::Mutex<UpstreamGate>>,
}

impl AppState {
    pub fn new(schedule: &str, clock: Clock) -> Self {
        Self {
            snapshot: Arc::default(),
            next_refresh: Arc::default(),
            schedule: schedule.into(),
            stats: Arc::new(stats::Stats::new(clock())),
            clock,
            website: ims_website::WebsiteCache::new(true, true),
            observations: Arc::new(crate::observations::ObservationStore::new(
                crate::cache_dir(),
                "https://ims.gov.il/en",
                true,
            )),
            max_age: chrono::Duration::zero(),
            refresh_opts: RefreshOptions {
                offline: true,
                ims_json: true,
            },
            last_attempt: Arc::default(),
            refresh_lock: Arc::default(),
            upstream: Arc::default(),
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_snapshot(&self, snapshot: Snapshot) {
        *self.snapshot.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(snapshot));
    }

    fn next_refresh(&self) -> Option<DateTime<Utc>> {
        *self.next_refresh.read().unwrap_or_else(|e| e.into_inner())
    }

    fn set_next_refresh(&self, t: Option<DateTime<Utc>>) {
        *self.next_refresh.write().unwrap_or_else(|e| e.into_inner()) = t;
    }

    /// Stale-while-revalidate: if the last attempt (scheduled or on demand) is older than
    /// `max_age`, start a refresh in the background and return true. The caller keeps
    /// serving the data already loaded. Attempts count even when they fail, so an upstream
    /// outage is not hammered by page loads.
    fn revalidate_if_stale(&self) -> bool {
        if self.max_age <= chrono::Duration::zero() {
            return false;
        }
        if self.upstream_blocked() {
            return false;
        }
        let now = self.now();
        {
            // Check and claim under one lock so concurrent page loads start one refresh.
            let mut last = self.last_attempt.write().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| now - t < self.max_age) {
                return false;
            }
            *last = Some(now);
        }
        let state = self.clone();
        tokio::spawn(async move { refresh(&state, state.refresh_opts).await });
        true
    }

    /// Whether the floor or a failure backoff currently forbids calling IMS.
    fn upstream_blocked(&self) -> bool {
        let gate = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        gate.not_before.is_some_and(|t| self.now() < t)
    }

    /// Record a finished download: the next one is allowed after the floor, or after an
    /// exponential backoff if any source failed.
    fn note_upstream(&self, failed: bool) {
        let mut gate = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        gate.failures = if failed {
            gate.failures.saturating_add(1)
        } else {
            0
        };
        let wait = if failed {
            (MIN_UPSTREAM_INTERVAL * (1 << gate.failures.min(4))).min(MAX_UPSTREAM_BACKOFF)
        } else {
            MIN_UPSTREAM_INTERVAL
        };
        gate.not_before = Some(self.now() + wait);
    }

    /// Whether a refresh is running right now.
    fn refresh_in_flight(&self) -> bool {
        self.refresh_lock.try_lock().is_err()
    }

    fn require_snapshot(&self) -> Result<Arc<Snapshot>, ApiError> {
        self.snapshot().ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "forecast not loaded yet, try again shortly",
            )
        })
    }
}

/// JSON error body in Open-Meteo's style: `{"error": true, "reason": "..."}`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    reason: String,
}

impl ApiError {
    pub fn new(status: StatusCode, reason: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.into(),
        }
    }

    pub fn bad_request(reason: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, reason)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"error": true, "reason": self.reason})),
        )
            .into_response()
    }
}

/// How a request identifies a location.
pub enum LocationQuery<'a> {
    Name(&'a str),
    Coords(f64, f64),
}

/// A location resolved against a snapshot.
pub struct Resolved<'a> {
    pub location: &'a Location,
    pub hourly: &'a [HourlyPoint],
    /// IMS daily summaries (empty without the JSON source).
    pub daily: &'a [DailySummary],
    /// Distance from the requested coordinates, if coordinates were given.
    pub distance_km: Option<f64>,
}

pub fn resolve<'a>(snap: &'a Snapshot, query: LocationQuery) -> Result<Resolved<'a>, ApiError> {
    let (location, distance_km) = match query {
        LocationQuery::Name(name) => {
            let loc = crate::find_location(name, &snap.data)
                .map_err(|e| ApiError::new(StatusCode::NOT_FOUND, e.to_string()))?;
            (loc, None)
        }
        LocationQuery::Coords(lat, lon) => {
            if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                return Err(ApiError::bad_request(
                    "latitude must be in [-90, 90] and longitude in [-180, 180]",
                ));
            }
            let (loc, d) = crate::nearest_location(lat, lon, &snap.data)
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no locations loaded"))?;
            if d > MAX_DISTANCE_KM {
                return Err(ApiError::bad_request(format!(
                    "no IMS forecast location within {MAX_DISTANCE_KM} km of ({lat}, {lon}); \
                     nearest is {} at {d:.0} km",
                    loc.location_meta_data.location_name_eng.trim()
                )));
            }
            (loc, Some(d))
        }
    };
    let index = snap
        .data
        .location
        .iter()
        .position(|l| std::ptr::eq(l, location))
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the location is not in the loaded forecast",
            )
        })?;
    Ok(Resolved {
        location,
        hourly: &snap.hourly[index],
        daily: snap.daily(location.location_meta_data.location_id),
        distance_km,
    })
}

/// Round to `decimals` places, for tidy JSON numbers from `f32` sources.
pub fn round(v: f64, decimals: i32) -> f64 {
    let p = 10f64.powi(decimals);
    (v * p).round() / p
}

/// Parse a cron expression. Accepts the `cron` crate's 6/7 field form (with seconds)
/// and standard 5 field cron (seconds default to 0).
pub fn parse_schedule(expr: &str) -> Result<Schedule, String> {
    let expr = expr.trim();
    let full = if expr.split_whitespace().count() == 5 {
        format!("0 {expr}")
    } else {
        expr.to_string()
    };
    Schedule::from_str(&full).map_err(|e| format!("invalid cron expression {expr:?}: {e}"))
}

/// The web UI built by trunk: `(url path, content type, bytes, gzipped bytes)`; see build.rs.
static WEB_ASSETS: &[(&str, &str, &[u8], &[u8])] =
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

/// Pages of the single-page app; each is served `index.html`.
const PAGES: [&str; 2] = ["/", "/status"];

async fn web_asset(uri: axum::http::Uri, headers: axum::http::HeaderMap) -> Response {
    let path = uri.path().trim_end_matches('/');
    let path = if path.is_empty() || PAGES.contains(&path) {
        "/index.html"
    } else {
        path
    };
    let Some((_, content_type, bytes, gz)) = WEB_ASSETS.iter().find(|a| a.0 == path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    // trunk puts a content hash in asset names; the rest must be revalidated.
    let hashed = !matches!(path, "/index.html" | "/sw.js" | "/manifest.webmanifest")
        && !path.starts_with("/icon");
    let cache = if hashed {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let accepts_gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("gzip"));
    let mut response = if accepts_gzip && gz.len() < bytes.len() {
        ([(header::CONTENT_ENCODING, "gzip")], *gz).into_response()
    } else {
        (*bytes).into_response()
    };
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    response
}

/// Readiness probe: 200 "ok" once a forecast is loaded, 503 before that.
#[utoipa::path(get, path = "/healthz", tag = "ops",
    responses((status = 200, description = "Forecast loaded", body = String), (status = 503, description = "Forecast not loaded yet", body = String)))]
async fn healthz(axum::extract::State(state): axum::extract::State<AppState>) -> Response {
    match state.snapshot() {
        Some(_) => "ok".into_response(),
        None => (StatusCode::SERVICE_UNAVAILABLE, "forecast not loaded").into_response(),
    }
}

async fn allow_any_origin(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response
}

/// Browser and CDN lifetimes for a public response: `(Cache-Control, CDN-Cache-Control)`.
///
/// The CDN gets its own header (RFC 9213) because `s-maxage` implies `proxy-revalidate`, which
/// disables stale-while-revalidate and stale-if-error at the edge. The edge serves a stale copy
/// while it refetches, and for a day if the origin errors. Browsers keep a short lifetime; the
/// web UI adds `v=<fetched_at>` to its requests so a refresh is never masked by a cached copy.
fn cache_policy(path: &str, stale: bool) -> (&'static str, Option<&'static str>) {
    const NONE: (&str, Option<&str>) = ("no-store", None);
    if stale {
        return NONE;
    }
    match path {
        "/v1/forecast" => (
            "public, max-age=60",
            Some("max-age=300, stale-while-revalidate=300, stale-if-error=86400"),
        ),
        "/v1/search" => (
            "public, max-age=3600",
            Some("max-age=86400, stale-while-revalidate=86400, stale-if-error=604800"),
        ),
        "/openapi.json" => (
            "public, max-age=300",
            Some("max-age=3600, stale-while-revalidate=3600, stale-if-error=86400"),
        ),
        "/api/ims" => (
            "public, max-age=30",
            Some("max-age=60, stale-while-revalidate=240, stale-if-error=86400"),
        ),
        _ => match path.split('/').collect::<Vec<_>>().as_slice() {
            ["", "en" | "he", "full_forecast_data", _] => (
                "public, max-age=60",
                Some("max-age=900, stale-while-revalidate=900, stale-if-error=86400"),
            ),
            ["", "en" | "he", "now_analysis", _] | ["", "en" | "he", "warnings"] => (
                "public, max-age=30",
                Some("max-age=60, stale-while-revalidate=240, stale-if-error=86400"),
            ),
            ["", "en" | "he", "radar_satellite"] => (
                "public, max-age=60",
                Some("max-age=300, stale-while-revalidate=300, stale-if-error=86400"),
            ),
            [
                "",
                "en" | "he",
                "locations_info" | "warnings_metadata" | "weather_codes" | "wind_directions"
                | "regions" | "sea_regions",
            ] => (
                "public, max-age=3600",
                Some("max-age=86400, stale-while-revalidate=86400, stale-if-error=604800"),
            ),
            _ => NONE,
        },
    }
}

async fn cache_headers(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let path = request.uri().path().to_owned();
    let private = request.headers().contains_key(header::AUTHORIZATION)
        || request.headers().contains_key(header::COOKIE)
        || request.headers().contains_key("hx-request");
    let mut response = next.run(request).await;
    let stale = response
        .headers()
        .get("x-ims-stale")
        .is_some_and(|v| v == "true");
    let policy = if private
        || stale
        || !response.status().is_success()
        || response.headers().contains_key(header::SET_COOKIE)
    {
        Some(("no-store", None))
    } else if response.headers().contains_key(header::CACHE_CONTROL)
        || response.headers().contains_key(header::EXPIRES)
    {
        None
    } else {
        Some(cache_policy(&path, false))
    };
    if let Some((browser, cdn)) = policy {
        let h = response.headers_mut();
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static(browser));
        if let Some(cdn) = cdn {
            h.insert("cdn-cache-control", HeaderValue::from_static(cdn));
        }
    }
    response
}

/// All routes, with `/mcp` accepting any `Host`.
pub fn router(state: AppState) -> Router {
    router_with_mcp(state, Some(mcp::HttpOptions::default()))
}

/// All routes; `/mcp` only with `mcp` options.
pub fn router_with_mcp(state: AppState, mcp: Option<mcp::HttpOptions>) -> Router {
    let routes = match mcp {
        Some(opts) => Router::new().route_service("/mcp", mcp::http_service(state.clone(), opts)),
        None => Router::new(),
    };
    routes
        .route("/healthz", get(healthz))
        .route("/llms.txt", get(docs::llms))
        .route("/docs", get(docs::docs_root))
        .route("/docs/", get(docs::docs_index))
        .route("/docs/{file}", get(docs::docs_page))
        .route("/openapi.json", get(openapi::openapi))
        .route("/api/status", get(api::status))
        .route("/api/ims", get(api::extras))
        .route("/api/refresh", post(api::refresh_if_stale))
        .route("/{language}/now_analysis/{lid}", get(ims_website::current))
        .route(
            "/{language}/full_forecast_data/{lid}",
            get(ims_website::forecast),
        )
        .route("/{language}/locations_info", get(ims_website::locations))
        .route("/{language}/warnings", get(ims_website::warnings))
        .route(
            "/{language}/warnings_metadata",
            get(ims_website::warnings_metadata),
        )
        .route("/{language}/weather_codes", get(ims_website::weather_codes))
        .route(
            "/{language}/wind_directions",
            get(ims_website::wind_directions),
        )
        .route("/{language}/regions", get(ims_website::regions))
        .route("/{language}/sea_regions", get(ims_website::sea_regions))
        .route(
            "/{language}/radar_satellite",
            get(ims_website::radar_satellite),
        )
        .route("/v1/forecast", get(openmeteo::forecast))
        .route("/v1/search", get(api::search))
        .route(
            "/weatherapi/locationforecast/2.0/compact",
            get(metno::compact),
        )
        .route(
            "/weatherapi/locationforecast/2.0/complete",
            get(metno::complete),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            stats::track,
        ))
        .route_layer(axum::middleware::from_fn(telemetry::http))
        .fallback(web_asset)
        .layer(axum::middleware::map_response(allow_any_origin))
        .layer(axum::middleware::from_fn(cache_headers))
        .with_state(state)
}

/// What a refresh downloads.
#[derive(Clone, Copy)]
pub struct RefreshOptions {
    /// Only use cached copies.
    pub offline: bool,
    /// Also fetch the IMS website JSON (hourly forecast, warnings).
    pub ims_json: bool,
}

/// Each source's outcome is appended to `results`.
fn fetch_extras(
    offline: bool,
    prev: Extras,
    now: DateTime<Utc>,
    results: &mut Vec<SourceResult>,
) -> Extras {
    fn ok_or_warn<T>(
        results: &mut Vec<SourceResult>,
        what: &str,
        r: Result<T, crate::Error>,
    ) -> Option<T> {
        results.push(SourceResult {
            name: what.into(),
            error: r.as_ref().err().map(ToString::to_string),
        });
        r.inspect_err(|e| warn!("{what} unavailable, keeping previous copy: {e}"))
            .ok()
    }
    let full = ok_or_warn(
        results,
        "IMS hourly forecast",
        ims_json::fetch(
            ims_json::FULL_FORECAST,
            offline,
            ims_json::parse_full_forecast,
        ),
    );
    let metadata = ok_or_warn(
        results,
        "IMS warnings metadata",
        ims_json::fetch(ims_json::WARNINGS_METADATA, offline, |s| {
            serde_json::from_str::<serde_json::Value>(s)?;
            Ok(s.to_string())
        }),
    );
    let warnings = ok_or_warn(
        results,
        "IMS warnings",
        ims_json::fetch(ims_json::WARNINGS, offline, |s| {
            ims_json::parse_warnings(s, metadata.as_deref())
        }),
    );
    let regions = ok_or_warn(
        results,
        "IMS location regions",
        ims_json::fetch(
            ims_json::LOCATIONS_INFO,
            offline,
            ims_json::parse_location_regions,
        ),
    );
    Extras {
        full_fetched_at: if full.is_some() {
            Some(now)
        } else {
            prev.full_fetched_at
        },
        full: full.map(Arc::new).or(prev.full),
        warnings: warnings.map(Arc::new).or(prev.warnings),
        regions: regions.map(Arc::new).or(prev.regions),
    }
}

/// Download (or fall back to cached copies of) the forecast and publish it to `state`.
/// If the XML fails but an earlier snapshot exists, it is rebuilt with any new JSON data.
pub async fn refresh(state: &AppState, opts: RefreshOptions) {
    use tracing::Instrument;
    refresh_inner(state, opts)
        .instrument(tracing::info_span!("refresh forecast"))
        .await
}

async fn refresh_inner(state: &AppState, opts: RefreshOptions) {
    let _one_at_a_time = state.refresh_lock.lock().await;
    if !opts.offline && state.upstream_blocked() {
        info!("skipping IMS refresh: minimum interval or failure backoff in effect");
        return;
    }
    let prev = state.snapshot();
    let prev_extras = prev.as_ref().map(|s| s.extras.clone()).unwrap_or_default();
    let now = state.now();
    *state
        .last_attempt
        .write()
        .unwrap_or_else(|e| e.into_inner()) = Some(now);
    let started = std::time::Instant::now();
    let span = tracing::Span::current();
    let result = tokio::task::spawn_blocking(move || {
        let _entered = span.entered();
        let xml = tracing::info_span!("fetch forecast xml", sentry.op = "http.client")
            .in_scope(|| crate::get_israeli_weather_forecast(opts.offline));
        let mut sources = vec![SourceResult {
            name: "forecast xml".into(),
            error: xml.as_ref().err().map(ToString::to_string),
        }];
        let extras = if opts.ims_json {
            tracing::info_span!("fetch ims json", sentry.op = "http.client")
                .in_scope(|| fetch_extras(opts.offline, prev_extras, now, &mut sources))
        } else {
            Extras::default()
        };
        (xml, extras, sources)
    })
    .await;
    let result = result.map(|(xml, extras, sources)| {
        if !opts.offline {
            state.note_upstream(sources.iter().any(|s| s.error.is_some()));
        }
        state.stats.record_refresh(Refresh {
            started_at: now,
            duration_ms: started.elapsed().as_millis() as u64,
            sources,
        });
        (xml, extras)
    });
    match result {
        Ok((Ok(data), extras)) => {
            let locations = data.location.len();
            let hourly_json = extras.full.is_some();
            state.set_snapshot(Snapshot::with_extras(data, now, extras));
            info!(locations, hourly_json, "forecast refreshed");
        }
        Ok((Err(e), extras)) => {
            warn!("forecast xml refresh failed, keeping previous data: {e}");
            if let Some(prev) = prev {
                state.set_snapshot(Snapshot::with_extras(
                    prev.data.clone(),
                    prev.fetched_at,
                    extras,
                ));
            }
        }
        Err(e) => {
            if !opts.offline {
                state.note_upstream(true);
            }
            error!("forecast refresh task panicked: {e}");
        }
    }
}

async fn run_scheduler(state: AppState, schedule: Schedule, opts: RefreshOptions) {
    loop {
        let Some(next) = schedule.upcoming(Jerusalem).next() else {
            warn!("cron schedule has no upcoming runs; stopping refreshes");
            state.set_next_refresh(None);
            return;
        };
        let next = next.with_timezone(&Utc);
        state.set_next_refresh(Some(next));
        let wait = (next - Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(wait).await;
        refresh(&state, opts).await;
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutting down");
}

pub struct ServeOptions {
    pub listen: SocketAddr,
    pub data: DataOptions,
    /// Serve MCP at `/mcp` with these options; `None` leaves it out.
    pub mcp: Option<mcp::HttpOptions>,
}

/// How the forecast is kept up to date, for `weather serve` and `weather mcp`.
pub struct DataOptions {
    pub schedule: String,
    pub refresh: RefreshOptions,
    /// Minutes; a page load or MCP call refreshes if the last refresh is older. 0 disables.
    pub max_age_minutes: u32,
}

/// State wired to IMS as `opts` says, with the refresh schedule checked.
fn configured_state(opts: &DataOptions) -> Result<(AppState, Schedule), String> {
    let schedule = parse_schedule(&opts.schedule)?;
    let mut state = AppState::new(&opts.schedule, Arc::new(Utc::now));
    state.website = ims_website::WebsiteCache::new(opts.refresh.offline, opts.refresh.ims_json);
    state.observations = Arc::new(crate::observations::ObservationStore::new(
        crate::cache_dir(),
        &crate::non_empty_env("WEATHER_IMS_BASE_URL")
            .unwrap_or_else(|| "https://ims.gov.il/en".into()),
        opts.refresh.offline,
    ));
    state.max_age = chrono::Duration::minutes(opts.max_age_minutes.into());
    state.refresh_opts = opts.refresh;
    Ok((state, schedule))
}

/// Run the server until SIGINT/SIGTERM.
pub async fn serve(opts: ServeOptions) -> Result<(), Box<dyn std::error::Error>> {
    let (state, schedule) = configured_state(&opts.data)?;
    let refresh_opts = opts.data.refresh;

    refresh(&state, refresh_opts).await;
    if state.snapshot().is_none() {
        warn!("no forecast available yet; serving 503 until the next successful refresh");
    }
    tokio::spawn(run_scheduler(state.clone(), schedule, refresh_opts));

    let listener = tokio::net::TcpListener::bind(opts.listen).await?;
    eprintln!(
        "weather server listening on http://{}",
        listener.local_addr()?
    );
    serve_http1(listener, router_with_mcp(state, opts.mcp)).await;
    Ok(())
}

/// `weather mcp`: the MCP tools over stdin/stdout, with the same scheduled refreshes as
/// `weather serve`. The first download runs in the background so the client's handshake is
/// answered at once; tool calls wait for it.
pub async fn serve_mcp_stdio(opts: DataOptions) -> Result<(), Box<dyn std::error::Error>> {
    let (state, schedule) = configured_state(&opts)?;
    let first = {
        let state = state.clone();
        let refresh_opts = opts.refresh;
        tokio::spawn(async move {
            refresh(&state, refresh_opts).await;
            run_scheduler(state, schedule, refresh_opts).await;
        })
    };
    // Let the first refresh take the lock (it records the attempt while holding it) before any
    // tool call can look for a snapshot, so calls wait for it instead of failing.
    while state
        .last_attempt
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_none()
        && !first.is_finished()
    {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let result = mcp::serve_stdio(state).await;
    first.abort();
    result
}

/// Like `axum::serve`, but with Title-Case response header names. HTTP header names are
/// case-insensitive, yet some MET Norway clients (e.g. `metno-locationforecast`) look up
/// `Last-Modified` case-sensitively, and api.met.no sends it that way over HTTP/1.1.
async fn serve_http1(listener: tokio::net::TcpListener, app: Router) {
    use hyper_util::rt::TokioIo;
    use hyper_util::server::graceful::GracefulShutdown;
    use hyper_util::service::TowerToHyperService;

    let graceful = GracefulShutdown::new();
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(conn) => conn,
                Err(e) => {
                    // e.g. too many open files: back off instead of spinning.
                    warn!("accept failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = &mut shutdown => break,
        };
        let conn = hyper::server::conn::http1::Builder::new()
            .title_case_headers(true)
            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app.clone()));
        let conn = graceful.watch(conn);
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::debug!(%peer, "connection error: {e}");
            }
        });
    }
    // Let in-flight requests finish, but don't hang on idle keep-alive clients.
    tokio::select! {
        _ = graceful.shutdown() => {}
        _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub const FIXTURE: &str = include_str!("../../isr_cities_1week_6hr_forecast.xml");
    const FULL: &str = include_str!("../../tests/fixtures/ims_full_forecast_data.json");
    const WARNINGS: &str = include_str!("../../tests/fixtures/ims_warnings.json");
    const METADATA: &str = include_str!("../../tests/fixtures/ims_warnings_metadata.json");
    const LOCATIONS: &str = include_str!("../../tests/fixtures/ims_locations_info.json");

    /// Just before the fixtures were downloaded: 21:45 Israel time.
    pub const NOW: &str = "2026-09-30T18:45:00Z";

    fn clock(now: &str) -> Clock {
        let now: DateTime<Utc> = DateTime::parse_from_rfc3339(now).unwrap().into();
        Arc::new(move || now)
    }

    pub fn fixture_extras() -> Extras {
        Extras {
            full: Some(Arc::new(ims_json::parse_full_forecast(FULL).unwrap())),
            warnings: Some(Arc::new(
                ims_json::parse_warnings(WARNINGS, Some(METADATA)).unwrap(),
            )),
            regions: Some(Arc::new(
                ims_json::parse_location_regions(LOCATIONS).unwrap(),
            )),
            full_fetched_at: None,
        }
    }

    /// XML fixture only (the fallback path), clock frozen at `now`.
    pub fn xml_state_at(now: &str) -> AppState {
        let state = AppState::new(DEFAULT_SCHEDULE, clock(now));
        let data = crate::parse_forecast(FIXTURE).unwrap();
        state.set_snapshot(Snapshot::new(data, state.now()));
        state
    }

    /// XML plus IMS JSON fixtures, clock frozen at `now`.
    pub fn state_at(now: &str) -> AppState {
        let state = AppState::new(DEFAULT_SCHEDULE, clock(now));
        let data = crate::parse_forecast(FIXTURE).unwrap();
        state.set_snapshot(Snapshot::with_extras(data, state.now(), fixture_extras()));
        state
    }

    pub async fn request(
        state: AppState,
        uri: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let response = router(state)
            .oneshot(
                axum::http::Request::get(uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    pub async fn get_json(state: AppState, uri: &str) -> (StatusCode, serde_json::Value) {
        let (status, _, body) = request(state, uri).await;
        let json = serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
        (status, json)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[tokio::test]
    async fn stale_page_load_starts_exactly_one_background_refresh() {
        let mut state = state_at(NOW);
        state.max_age = chrono::Duration::minutes(15);
        assert!(state.revalidate_if_stale());
        assert!(
            !state.revalidate_if_stale(),
            "second load must not start another"
        );
        // Refreshes serialise: while one holds the lock, it reports as in flight.
        let guard = state.refresh_lock.lock().await;
        assert!(state.refresh_in_flight());
        drop(guard);
    }

    #[tokio::test]
    async fn ims_floor_and_failure_backoff() {
        let mut state = state_at(NOW);
        state.max_age = chrono::Duration::minutes(1);
        assert!(!state.upstream_blocked(), "first download is allowed");
        let wait = |s: &AppState| s.upstream.lock().unwrap().not_before.unwrap() - s.now();
        state.note_upstream(false);
        assert!(state.upstream_blocked());
        assert_eq!(wait(&state), chrono::Duration::minutes(5));
        // While blocked, a stale page load must not start a refresh.
        assert!(!state.revalidate_if_stale());
        for minutes in [10, 20, 40, 60, 60] {
            state.note_upstream(true);
            assert_eq!(wait(&state), chrono::Duration::minutes(minutes));
        }
        state.note_upstream(false);
        assert_eq!(wait(&state), chrono::Duration::minutes(5), "success resets");
    }

    #[tokio::test]
    async fn page_load_refresh_is_skipped_while_recent() {
        let mut state = state_at(NOW);
        // Disabled: never refreshes.
        assert!(!state.revalidate_if_stale());
        // Enabled, but an attempt just happened: still reuses the loaded data.
        state.max_age = chrono::Duration::minutes(15);
        *state.last_attempt.write().unwrap() = Some(state.now() - chrono::Duration::minutes(14));
        let (status, json) = {
            let response = tower::ServiceExt::oneshot(
                router(state.clone()),
                axum::http::Request::post("/api/refresh")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            let status = response.status();
            let body = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            )
        };
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["refreshing"], false);
        assert_eq!(json["fetched_at"], "2026-09-30T18:45:00Z");
    }

    #[tokio::test]
    async fn version_param_is_ignored_by_cached_endpoints() {
        let q = "latitude=32.08&longitude=34.78";
        for path in ["/v1/forecast", "/api/ims"] {
            let (status, _, _) = request(state_at(NOW), &format!("{path}?{q}&v=1759257900")).await;
            assert_eq!(status, StatusCode::OK, "{path}");
        }
    }

    #[test]
    fn shared_cache_policy_is_explicit() {
        let cdn = |p| cache_policy(p, false).1.unwrap();
        assert!(cdn("/v1/forecast").starts_with("max-age=300, stale-while-revalidate"));
        assert!(cdn("/en/full_forecast_data/2").starts_with("max-age=900,"));
        // s-maxage and must-revalidate would disable stale-while-revalidate at the CDN.
        for p in [
            "/v1/forecast",
            "/v1/search",
            "/api/ims",
            "/en/warnings",
            "/openapi.json",
        ] {
            let (browser, cdn) = cache_policy(p, false);
            assert!(!browser.contains("s-maxage") && !browser.contains("must-revalidate"));
            assert!(cdn.unwrap().contains("stale-if-error"), "{p}");
        }
        for p in [
            "/en/warnings",
            "/healthz",
            "/api/status",
            "/api/refresh",
            "/unknown",
        ] {
            let stale = p == "/en/warnings";
            assert_eq!(cache_policy(p, stale), ("no-store", None), "{p}");
        }
    }

    #[tokio::test]
    async fn cache_headers_on_public_and_health_routes() {
        let (status, headers, _) = request(state_at(NOW), "/v1/search?name=Tel").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=3600");
        assert!(
            headers["cdn-cache-control"]
                .to_str()
                .unwrap()
                .contains("max-age=86400")
        );
        let (_, headers, _) = request(state_at(NOW), "/healthz").await;
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(!headers.contains_key("cdn-cache-control"));
        let (_, headers, _) = request(state_at(NOW), "/nope.js").await;
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    }

    #[test]
    fn parse_schedule_accepts_5_and_6_fields() {
        assert!(parse_schedule("7 * * * *").is_ok());
        assert!(parse_schedule(DEFAULT_SCHEDULE).is_ok());
        assert!(parse_schedule("every hour").is_err());
    }

    #[test]
    fn five_field_schedule_runs_at_second_zero() {
        use chrono::Timelike;
        let next = parse_schedule("*/15 * * * *")
            .unwrap()
            .upcoming(Utc)
            .next()
            .unwrap();
        assert_eq!(next.second(), 0);
        assert_eq!(next.minute() % 15, 0);
    }

    #[test]
    fn round_decimals() {
        assert_eq!(round(22.600000381, 1), 22.6);
        assert_eq!(round(0.126, 2), 0.13);
    }

    #[tokio::test]
    async fn serves_index_html() {
        let (status, headers, body) = request(state_at(NOW), "/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        assert!(body.contains("<title>"));
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");

        let (status, _, page) = request(state_at(NOW), "/status").await;
        assert_eq!((status, page), (StatusCode::OK, body));
        let (status, _, _) = request(state_at(NOW), "/nope.js").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn http1_headers_are_title_case() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve_http1(listener, router(state_at(NOW))));
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"GET /weatherapi/locationforecast/2.0/compact?lat=32.08&lon=34.78 HTTP/1.1\r\n\
              Host: x\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut raw = vec![];
        tcp.read_to_end(&mut raw).await.unwrap();
        let head = String::from_utf8_lossy(&raw);
        let head = head.split("\r\n\r\n").next().unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("\r\nLast-Modified: "), "{head}");
        assert!(
            head.contains("\r\nContent-Type: application/json"),
            "{head}"
        );
    }

    #[test]
    fn web_assets_have_index_and_smaller_gzip_for_text() {
        let (_, ty, bytes, gz) = WEB_ASSETS.iter().find(|a| a.0 == "/index.html").unwrap();
        assert!(ty.starts_with("text/html"));
        assert!(!bytes.is_empty() && !gz.is_empty());
    }

    #[tokio::test]
    async fn healthz_reflects_data_availability() {
        let empty = AppState::new(DEFAULT_SCHEDULE, Arc::new(Utc::now));
        assert_eq!(
            request(empty.clone(), "/healthz").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let (status, json) = get_json(empty, "/v1/search?name=haifa").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json["error"], true);
        assert_eq!(request(state_at(NOW), "/healthz").await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn cors_header_on_api_responses() {
        let (_, headers, _) = request(state_at(NOW), "/v1/search?name=haifa").await;
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    }

    #[test]
    fn snapshot_prefers_ims_hourly_rows() {
        use crate::hourly::Source;
        let snap = state_at(NOW).snapshot().unwrap();
        let tlv = resolve(&snap, LocationQuery::Name("Tel Aviv Coast")).unwrap();
        // The JSON fixture starts at 23:00 Israel time (20:00Z).
        let start: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-09-30T20:00:00Z")
            .unwrap()
            .into();
        let next_week: Vec<_> = tlv
            .hourly
            .iter()
            .filter(|p| p.time_utc() >= start && p.time_utc() < start + chrono::Duration::days(6))
            .collect();
        assert!(next_week.len() >= 6 * 24 - 1);
        assert!(next_week.iter().all(|p| p.source == Source::Ims));
        assert!(
            next_week
                .iter()
                .any(|p| p.precipitation_probability.is_some())
        );
        assert!(!tlv.daily.is_empty());
        // Locations without JSON rows fall back to interpolated XML.
        let haifa = resolve(&snap, LocationQuery::Name("Haifa")).unwrap();
        assert!(
            haifa
                .hourly
                .iter()
                .any(|p| p.source == Source::Interpolated)
        );
        assert!(haifa.daily.is_empty());
    }

    #[test]
    fn xml_only_snapshot_is_interpolated() {
        use crate::hourly::Source;
        let snap = xml_state_at(NOW).snapshot().unwrap();
        let tlv = resolve(&snap, LocationQuery::Name("Tel Aviv Coast")).unwrap();
        assert!(tlv.hourly.iter().any(|p| p.source == Source::Interpolated));
        assert!(tlv.daily.is_empty());
        assert!(snap.warnings_for(2, snap.fetched_at).is_empty());
        assert!(
            snap.country_forecast(NaiveDate::from_ymd_opt(2026, 10, 1).unwrap())
                .is_none()
        );
    }

    #[test]
    fn warnings_and_country_forecast() {
        let snap = state_at(NOW).snapshot().unwrap();
        let now: DateTime<Utc> = DateTime::parse_from_rfc3339(NOW).unwrap().into();
        // Tel Aviv - Yafo (84) is coastal: gets the sea swimming warning.
        let w = snap.warnings_for(84, now);
        assert!(w.iter().any(|w| w.warning_type.contains("Sea")));
        // Jerusalem (1) is inland: no sea warnings.
        assert!(
            snap.warnings_for(1, now)
                .iter()
                .all(|w| !w.warning_type.contains("Sea"))
        );
        let c = snap
            .country_forecast(NaiveDate::from_ymd_opt(2026, 10, 1).unwrap())
            .unwrap();
        assert!(!c.description.is_empty());
    }

    #[test]
    fn resolve_rejects_far_away_and_invalid_coordinates() {
        let state = state_at(NOW);
        let snap = state.snapshot().unwrap();
        // London
        let err = resolve(&snap, LocationQuery::Coords(51.5, -0.12))
            .err()
            .unwrap();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.reason.contains("nearest is"));
        let err = resolve(&snap, LocationQuery::Coords(95.0, 0.0))
            .err()
            .unwrap();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        let ok = resolve(&snap, LocationQuery::Coords(32.08, 34.78)).unwrap();
        assert_eq!(
            ok.location.location_meta_data.location_name_eng,
            "Tel Aviv Coast"
        );
        assert!(!ok.hourly.is_empty());
    }
}
