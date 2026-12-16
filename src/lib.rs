//! Israel Meteorological Service (IMS) forecasts: download, cache and query.
//!
//! The library downloads the IMS XML forecast ([`get_israeli_weather_forecast`]) and the IMS
//! website JSON ([`ims_website`]), keeps them in an on-disk cache, and answers queries from that
//! cache. [`client`] is the high-level client the Python bindings use; [`hourly`] builds hourly
//! forecasts, and [`observations`] finds the nearest station reading. With the `server` feature,
//! `server` serves Open-Meteo and MET Norway compatible APIs, an MCP endpoint and the web UI.
//!
//! Human docs: README.md and docs/. Machine-readable API: `GET /openapi.json` on `weather serve`.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;
use tracing::{error, instrument, trace, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::FmtSpan;

use cached_path::Cache;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Asia::Jerusalem;
use serde_xml_rs::from_str;

pub mod client;
pub mod hourly;
mod http;
pub mod ims_json;
pub mod ims_structs;
pub mod ims_website;
pub mod observations;
#[cfg(feature = "server")]
pub mod server;

static DEFAULT_WEATHER_URL: &str =
    "https://ims.gov.il/sites/default/files/ims_data/xml_files/isr_cities_1week_6hr_forecast.xml";

/// Format IMS uses for `ForecastTime` (Israel local wall-clock time).
const IMS_TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// Each IMS forecast entry covers a 6 hour block.
const FORECAST_INTERVAL_HOURS: u8 = 6;

#[derive(Debug)]
pub enum Error {
    /// Downloading or reading the cached forecast failed.
    Cache(cached_path::Error),
    /// Reading the cached forecast file failed.
    Io(std::io::Error),
    /// The forecast XML could not be parsed.
    Xml(serde_xml_rs::Error),
    /// A `ForecastTime` value was not in the expected format.
    InvalidTime(String),
    /// No location matched the requested name.
    LocationNotFound {
        query: String,
        available: Vec<String>,
    },
    /// An HTTP request to IMS failed.
    Http(reqwest::Error),
    /// IMS JSON could not be parsed or had an unexpected shape.
    Json(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Cache(e) => write!(f, "failed to fetch forecast: {e}"),
            Error::Io(e) => write!(f, "failed to read cached forecast: {e}"),
            Error::Xml(e) => write!(f, "failed to parse forecast xml: {e}"),
            Error::InvalidTime(t) => write!(f, "invalid forecast time: {t:?}"),
            Error::LocationNotFound { query, available } => write!(
                f,
                "location {query:?} not found. Available locations: {}",
                available.join(", ")
            ),
            Error::Http(e) => write!(f, "request to IMS failed: {e}"),
            Error::Json(e) => write!(f, "unexpected IMS json: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Cache(e) => Some(e),
            Error::Io(e) => Some(e),
            Error::Xml(e) => Some(e),
            Error::Http(e) => Some(e),
            Error::InvalidTime(_) | Error::LocationNotFound { .. } | Error::Json(_) => None,
        }
    }
}

impl From<cached_path::Error> for Error {
    fn from(e: cached_path::Error) -> Self {
        Error::Cache(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::Http(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e.to_string())
    }
}

impl From<serde_xml_rs::Error> for Error {
    fn from(e: serde_xml_rs::Error) -> Self {
        Error::Xml(e)
    }
}

pub(crate) fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn weather_url() -> String {
    non_empty_env("WEATHER_URL").unwrap_or_else(|| DEFAULT_WEATHER_URL.to_string())
}

pub(crate) fn cache_dir() -> PathBuf {
    non_empty_env("WEATHER_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Log JSON to stderr. Level defaults to `warn` and can be overridden with `RUST_LOG`.
pub fn init_logging() {
    init_logging_with_default("warn");
}

/// Like [`init_logging`], with a custom default filter used when `RUST_LOG` is unset.
pub fn init_logging_with_default(default_filter: &str) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_span_events(FmtSpan::CLOSE)
        .with_env_filter(filter)
        .json()
        .try_init();
}

fn build_cache(offline: bool, dir: &std::path::Path) -> Result<Cache, Error> {
    // cached-path sends no User-Agent unless given a client builder that sets one.
    Ok(Cache::builder()
        .client_builder(http::builder())
        .dir(dir.to_path_buf())
        .connect_timeout(Duration::from_secs(60))
        .timeout(Duration::from_secs(60))
        .offline(offline)
        .build()?)
}

fn make_cache(offline: bool, dir: &std::path::Path, url: &str) -> Result<PathBuf, Error> {
    trace!("build cache offline={}", offline);

    match build_cache(offline, dir)?.cached_path(url) {
        Ok(path) => Ok(path),
        Err(e) if !offline => {
            warn!("Download failed, falling back to cached data: {}", e);
            Ok(build_cache(true, dir)?.cached_path(url)?)
        }
        Err(e) => Err(e.into()),
    }
}

/// Download (or reuse the cached copy of) the IMS forecast and parse it.
#[instrument]
pub fn get_israeli_weather_forecast(
    offline: bool,
) -> Result<ims_structs::LocationForecasts, Error> {
    forecast_with_config(offline, &cache_dir(), &weather_url())
}

pub(crate) fn forecast_with_config(
    offline: bool,
    dir: &std::path::Path,
    url: &str,
) -> Result<ims_structs::LocationForecasts, Error> {
    let xml_path = make_cache(offline, dir, url)?;
    trace!("{}", xml_path.display());
    let forecast_xml = std::fs::read_to_string(xml_path)?;
    parse_forecast(&forecast_xml)
}

/// Parse IMS forecast XML, normalising times to RFC 3339 and adding English weather descriptions.
pub fn parse_forecast(xml: &str) -> Result<ims_structs::LocationForecasts, Error> {
    let mut forecasts = from_str(xml).inspect_err(|e| notify_error(e, xml))?;
    transform_forecasts(&mut forecasts)?;
    trace!("forecast parsed successfully");
    Ok(forecasts)
}

fn notify_error(e: &serde_xml_rs::Error, xml: &str) {
    let head = xml.lines().take(50).collect::<Vec<_>>().join("\n");
    error!(
        "failed to parse xml because: {:?}\nhead of xml:\n{}\n...",
        e, head
    );
}

/// IMS publishes forecast times as Israel local wall-clock time without an offset.
/// Interpret them in `Asia/Jerusalem` so they compare correctly against the current time.
pub(crate) fn parse_time(time: &str) -> Result<DateTime<FixedOffset>, Error> {
    let naive = NaiveDateTime::parse_from_str(time.trim(), IMS_TIME_FORMAT)
        .map_err(|_| Error::InvalidTime(time.to_string()))?;
    let local = Jerusalem
        .from_local_datetime(&naive)
        // Ambiguous (clocks going back): pick the first occurrence.
        .earliest()
        // Non-existent (clocks jumping forward, e.g. 02:00 on DST start):
        // interpret with the pre-transition offset, which lands just after the gap.
        .or_else(|| {
            Jerusalem
                .from_local_datetime(&(naive - chrono::Duration::hours(1)))
                .earliest()
                .map(|t| t + chrono::Duration::hours(1))
        })
        .ok_or_else(|| Error::InvalidTime(time.to_string()))?;
    Ok(local.fixed_offset())
}

pub fn weather_code_to_str(code: i32) -> &'static str {
    weather_api::ims::label(code)
}

fn transform_forecasts(forecasts: &mut ims_structs::LocationForecasts) -> Result<(), Error> {
    for location in forecasts.location.iter_mut() {
        for forecast in location.location_data.forecast.iter_mut() {
            forecast.forecast_time = parse_time(&forecast.forecast_time)?.to_rfc3339();
            forecast.weather_code_english =
                Some(weather_code_to_str(forecast.weather_code).to_string());
        }
    }
    Ok(())
}

/// All location names in the forecast, in the order IMS lists them.
pub fn location_names(weather_data: &ims_structs::LocationForecasts) -> Vec<&str> {
    weather_data
        .location
        .iter()
        .map(|l| l.location_meta_data.location_name_eng.as_str())
        .collect()
}

/// Find a location by English name (case-insensitive, surrounding whitespace ignored).
pub fn find_location<'a>(
    search_for: &str,
    weather_data: &'a ims_structs::LocationForecasts,
) -> Result<&'a ims_structs::Location, Error> {
    let wanted = search_for.trim();
    weather_data
        .location
        .iter()
        .find(|location| {
            location
                .location_meta_data
                .location_name_eng
                .trim()
                .eq_ignore_ascii_case(wanted)
        })
        .ok_or_else(|| Error::LocationNotFound {
            query: search_for.to_string(),
            available: location_names(weather_data)
                .into_iter()
                .map(String::from)
                .collect(),
        })
}

/// Great-circle distance in km between two WGS84 points.
pub fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_KM: f64 = 6371.0;
    let (dlat, dlon) = ((lat2 - lat1).to_radians(), (lon2 - lon1).to_radians());
    let a = (dlat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_KM * a.sqrt().asin()
}

/// The IMS location closest to `(lat, lon)` and its distance in km.
pub fn nearest_location(
    lat: f64,
    lon: f64,
    weather_data: &ims_structs::LocationForecasts,
) -> Option<(&ims_structs::Location, f64)> {
    weather_data
        .location
        .iter()
        .map(|l| {
            let m = &l.location_meta_data;
            (
                l,
                haversine_km(lat, lon, m.display_lat as f64, m.display_lon as f64),
            )
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
}

/// Forecasts starting after `now`, enough 6 hour blocks to cover the next `next` hours.
pub fn forecasts_for_location_for_next_n_hours(
    next: u8,
    desired_location: &ims_structs::Location,
    now: DateTime<Utc>,
) -> Vec<&ims_structs::Forecast> {
    desired_location
        .location_data
        .forecast
        .iter()
        .filter(|forecast| {
            DateTime::parse_from_rfc3339(&forecast.forecast_time)
                .map(|time| time > now)
                .unwrap_or(false)
        })
        .take(next.div_ceil(FORECAST_INTERVAL_HOURS) as usize)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../isr_cities_1week_6hr_forecast.xml");

    fn fixture() -> ims_structs::LocationForecasts {
        parse_forecast(FIXTURE).expect("fixture should parse")
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    #[test]
    fn xml_download_identifies_the_app() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/forecast.xml", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc");
            request
        });
        let dir = std::env::temp_dir().join(format!("iwrs-ua-{}", std::process::id()));
        // The body is not a forecast, so this fails after downloading; only the request matters.
        let _ = forecast_with_config(false, &dir, &url);
        let request = server.join().unwrap().to_lowercase();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            request.contains(&format!("user-agent: {}", http::USER_AGENT.to_lowercase())),
            "{request}"
        );
        assert!(http::USER_AGENT.starts_with("israel-weather-rs/"));
    }

    #[test]
    fn parse_time_winter_is_utc_plus_2() {
        assert_eq!(
            parse_time("2023-01-31 02:00:00").unwrap().to_rfc3339(),
            "2023-01-31T02:00:00+02:00"
        );
    }

    #[test]
    fn parse_time_summer_is_utc_plus_3() {
        assert_eq!(
            parse_time("2025-07-01 14:00:00").unwrap().to_rfc3339(),
            "2025-07-01T14:00:00+03:00"
        );
    }

    #[test]
    fn parse_time_during_spring_forward_gap() {
        // Israel DST 2025 starts Friday 2025-03-28 at 02:00 -> 03:00, so 02:00 does not exist.
        let t = parse_time("2025-03-28 02:00:00").unwrap();
        assert_eq!(t.with_timezone(&Utc), utc("2025-03-28T00:00:00Z"));
    }

    #[test]
    fn parse_time_during_fall_back_overlap() {
        // Israel DST 2025 ends Sunday 2025-10-26 at 02:00 -> 01:00, so 01:30 happens twice.
        let t = parse_time("2025-10-26 01:30:00").unwrap();
        assert_eq!(t.to_rfc3339(), "2025-10-26T01:30:00+03:00");
    }

    #[test]
    fn parse_time_rejects_garbage() {
        assert!(matches!(
            parse_time("not a time"),
            Err(Error::InvalidTime(_))
        ));
    }

    #[test]
    fn weather_codes() {
        assert_eq!(weather_code_to_str(1250), "Clear");
        assert_eq!(weather_code_to_str(1140), "Rainy");
        assert_eq!(weather_code_to_str(0), "Unknown");
    }

    #[test]
    fn transform_weather_code() {
        let forecasts = fixture();
        let english = forecasts.location[0].location_data.forecast[0]
            .weather_code_english
            .as_deref();
        assert_eq!(english, Some("Cloudy"));
    }

    #[test]
    fn transform_forecast_times_to_israel_local_rfc3339() {
        let forecasts = fixture();
        let time = &forecasts.location[0].location_data.forecast[0].forecast_time;
        assert_eq!(time, "2026-09-29T03:00:00+03:00");
    }

    #[test]
    fn uv_index_is_parsed() {
        let forecasts = fixture();
        let first = &forecasts.location[0].location_data.forecast;
        let uv_max = first
            .iter()
            .filter_map(|f| f.uv_index)
            .fold(0.0_f32, f32::max);
        assert!(uv_max > 0.0, "UVIndex should be read from the xml");
        assert_eq!(first[0].uv_index_max, Some(0.0));
    }

    #[test]
    fn parse_forecast_rejects_invalid_xml() {
        assert!(matches!(parse_forecast("<nope>"), Err(Error::Xml(_))));
    }

    #[test]
    fn parse_forecast_rejects_invalid_time() {
        let xml = FIXTURE.replacen("2026-09-29 03:00:00", "yesterday", 1);
        assert!(matches!(parse_forecast(&xml), Err(Error::InvalidTime(_))));
    }

    #[test]
    fn test_init_logging_is_idempotent() {
        init_logging();
        init_logging();
    }

    #[test]
    fn test_find_location() {
        let forecasts = fixture();
        let location = find_location("Tel Aviv Coast", &forecasts).unwrap();
        assert_eq!(
            location.location_meta_data.location_name_eng,
            "Tel Aviv Coast"
        );
    }

    #[test]
    fn find_location_is_case_and_whitespace_insensitive() {
        let forecasts = fixture();
        let location = find_location("  tel aviv COAST ", &forecasts).unwrap();
        assert_eq!(
            location.location_meta_data.location_name_eng,
            "Tel Aviv Coast"
        );
    }

    #[test]
    fn find_location_not_found_lists_available() {
        let forecasts = fixture();
        let err = find_location("Atlantis", &forecasts).unwrap_err();
        match &err {
            Error::LocationNotFound { query, available } => {
                assert_eq!(query, "Atlantis");
                assert!(available.iter().any(|l| l == "Jerusalem"));
                assert_eq!(available.len(), forecasts.location.len());
            }
            other => panic!("unexpected error {other:?}"),
        }
        assert!(err.to_string().contains("Jerusalem"));
    }

    #[test]
    fn location_names_in_order() {
        let forecasts = fixture();
        let names = location_names(&forecasts);
        assert_eq!(names[0], "Jerusalem");
        assert!(names.contains(&"Tel Aviv Coast"));
    }

    #[test]
    fn test_forecasts_for_location_for_next_n_hours() {
        let forecasts = fixture();
        let location = find_location("Tel Aviv Coast", &forecasts).unwrap();
        // 18:45 UTC is 21:45 in Israel; samples are at 03, 09, 15 and 21 local.
        let next =
            forecasts_for_location_for_next_n_hours(24, location, utc("2026-09-30T18:45:00+00:00"));
        assert_eq!(next.len(), 4);
        assert_eq!(next[0].forecast_time, "2026-10-01T03:00:00+03:00");
    }

    #[test]
    fn next_n_hours_respects_israel_offset() {
        let forecasts = fixture();
        let location = find_location("Tel Aviv Coast", &forecasts).unwrap();
        // 00:30 UTC is 03:30 in Israel, so the 03:00 local forecast is already in the past.
        let next =
            forecasts_for_location_for_next_n_hours(6, location, utc("2026-10-01T00:30:00Z"));
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].forecast_time, "2026-10-01T09:00:00+03:00");
    }

    #[test]
    fn next_n_hours_rounds_up_to_whole_blocks() {
        let forecasts = fixture();
        let location = find_location("Tel Aviv Coast", &forecasts).unwrap();
        let now = utc("2026-09-30T18:45:00Z");
        assert_eq!(
            forecasts_for_location_for_next_n_hours(0, location, now).len(),
            0
        );
        assert_eq!(
            forecasts_for_location_for_next_n_hours(1, location, now).len(),
            1
        );
        assert_eq!(
            forecasts_for_location_for_next_n_hours(7, location, now).len(),
            2
        );
    }

    #[test]
    fn next_n_hours_after_forecast_ends_is_empty() {
        let forecasts = fixture();
        let location = find_location("Tel Aviv Coast", &forecasts).unwrap();
        let next =
            forecasts_for_location_for_next_n_hours(24, location, utc("2030-01-01T00:00:00Z"));
        assert!(next.is_empty());
    }

    #[test]
    fn haversine_known_distance() {
        // Tel Aviv Coast -> Jerusalem is roughly 54 km.
        let d = haversine_km(32.0821, 34.7802, 31.778, 35.2);
        assert!((50.0..58.0).contains(&d), "{d}");
        assert_eq!(haversine_km(31.0, 35.0, 31.0, 35.0), 0.0);
    }

    #[test]
    fn nearest_location_picks_closest() {
        let forecasts = fixture();
        let (loc, d) = nearest_location(32.08, 34.78, &forecasts).unwrap();
        assert_eq!(loc.location_meta_data.location_name_eng, "Tel Aviv Coast");
        assert!(d < 1.0);
        let (loc, _) = nearest_location(29.55, 34.95, &forecasts).unwrap();
        assert_eq!(loc.location_meta_data.location_name_eng, "Eilat");
    }

    #[test]
    fn nearest_location_empty() {
        let empty = ims_structs::LocationForecasts { location: vec![] };
        assert!(nearest_location(0.0, 0.0, &empty).is_none());
    }

    #[test]
    #[ignore = "requires network"]
    fn make_cache_online() {
        assert!(
            make_cache(false, &cache_dir(), &weather_url())
                .unwrap()
                .is_file()
        );
    }

    #[test]
    #[ignore = "requires network for initial download"]
    fn make_cache_offline() {
        make_cache(false, &cache_dir(), &weather_url()).unwrap();
        assert!(
            make_cache(true, &cache_dir(), &weather_url())
                .unwrap()
                .is_file()
        );
    }

    #[test]
    #[ignore = "requires network"]
    fn test_get_israeli_weather_forecast() {
        assert!(get_israeli_weather_forecast(false).is_ok());
    }
}
