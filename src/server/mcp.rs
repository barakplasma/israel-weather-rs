//! A built-in [MCP](https://modelcontextprotocol.io) server: the forecast data `weather serve`
//! holds, as read-only tools an AI agent can call.
//!
//! The same tools are served two ways:
//! - Streamable HTTP at `/mcp` on `weather serve` (stateless, JSON responses), and
//! - stdio with `weather mcp`, for MCP clients that start the server themselves.
//!
//! Both read the shared, scheduled [`Snapshot`](super::Snapshot): a tool call never downloads
//! the IMS bulk feeds itself. Like a page load it may start a background refresh once the data
//! is older than `--max-age-minutes`, within the server's IMS rate limits.

use std::sync::Arc;

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Utc};
use chrono_tz::Asia::Jerusalem;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{AppState, Snapshot, api, round};
use crate::hourly::{HourlyPoint, Source};
use crate::ims_structs::Location;

/// Most hourly rows one `get_forecast` call returns: IMS forecasts about a week ahead.
const MAX_HOURS: u16 = 168;
const DEFAULT_HOURS: u16 = 24;
/// Most candidates listed when a location name is ambiguous.
const MAX_CANDIDATES: usize = 10;

const INSTRUCTIONS: &str = "Weather forecasts for Israel from the Israel Meteorological \
Service (IMS), about 175 forecast locations. Name a location with its English IMS name (use \
search_locations to find it) or give latitude and longitude within Israel. Times are Israel \
local time (Asia/Jerusalem) with their UTC offset. Units: °C, km/h, mm, %. Each answer says \
when its data was downloaded from IMS.";

/// The MCP tool server. Cheap to clone: it shares the [`AppState`].
#[derive(Clone)]
pub struct WeatherMcp {
    state: AppState,
    tool_router: ToolRouter<Self>,
}

/// Where to look. Give either `location` or both `latitude` and `longitude`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct Place {
    /// English IMS location name, e.g. "Tel Aviv Coast" or "Jerusalem" (case-insensitive). A
    /// partial name works when it matches exactly one location.
    pub location: Option<String>,
    /// WGS84 latitude, used with `longitude` to pick the nearest IMS location (within 100 km).
    pub latitude: Option<f64>,
    /// WGS84 longitude.
    pub longitude: Option<f64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// Part of an English location name, case-insensitive. Leave out to list every location.
    pub query: Option<String>,
    /// Most results to return (1-200, default 200).
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ForecastParams {
    #[serde(flatten)]
    pub place: Place,
    /// How many hours ahead, starting with the current hour (1-168, default 24).
    pub hours: Option<u16>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct WarningsParams {
    /// Only the warnings for this place; leave all three out for every warning in Israel.
    #[serde(flatten)]
    pub place: Place,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct CountryForecastParams {
    /// Day of the written forecast, `YYYY-MM-DD` in Israel time (default today).
    pub date: Option<NaiveDate>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct LocationInfo {
    /// IMS location id.
    pub id: i16,
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    /// Metres above sea level.
    pub elevation_m: f64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchResult {
    pub locations: Vec<LocationInfo>,
    /// How many locations matched, before `limit`.
    pub total: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Hour {
    /// Start of the hour, Israel local time.
    pub time: DateTime<FixedOffset>,
    pub temperature_c: f32,
    pub feels_like_c: f32,
    pub relative_humidity_pct: f32,
    pub wind_speed_kmh: f32,
    /// Only in IMS hourly data.
    pub wind_gust_kmh: Option<f32>,
    /// Direction the wind comes from, degrees.
    pub wind_direction_deg: f32,
    /// Rain expected during the hour.
    pub precipitation_mm: f32,
    /// Only in IMS hourly data.
    pub precipitation_probability_pct: Option<f32>,
    pub uv_index: Option<f32>,
    /// IMS weather code and its English label.
    pub weather_code: i32,
    pub weather: &'static str,
    /// `ims`: published by IMS for this hour. `interpolated`: between 6-hourly IMS samples.
    pub source: Source,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Day {
    pub date: NaiveDate,
    pub min_temp_c: Option<f32>,
    pub max_temp_c: Option<f32>,
    pub weather: Option<&'static str>,
    pub uv_index_max: Option<f32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RainSummary {
    /// Rain expected over the returned hours.
    pub total_mm: f64,
    /// Highest hourly chance of rain over the returned hours; missing without IMS hourly data.
    pub max_probability_pct: Option<f32>,
    /// First returned hour with any rain expected.
    pub first_wet_hour: Option<DateTime<FixedOffset>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Forecast {
    pub location: LocationInfo,
    /// Distance from the given coordinates to the IMS location.
    pub distance_km: Option<f64>,
    pub rain: RainSummary,
    pub hourly: Vec<Hour>,
    /// IMS daily summaries from today on; empty without IMS hourly data.
    pub daily: Vec<Day>,
    /// When this data was downloaded from IMS.
    pub data_fetched_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Warning {
    pub alert_id: String,
    pub severity: String,
    /// IMS colour for the severity, e.g. "Yellow".
    pub color: String,
    #[serde(rename = "type")]
    pub warning_type: String,
    pub valid_from: DateTime<FixedOffset>,
    pub valid_to: DateTime<FixedOffset>,
    pub text: String,
    pub text_he: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Warnings {
    /// The location the warnings were filtered for; missing for all of Israel.
    pub location: Option<LocationInfo>,
    /// Warnings in effect now or later.
    pub warnings: Vec<Warning>,
    /// When the warnings were downloaded from IMS.
    pub data_fetched_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CountryForecast {
    /// The day the text is for: the requested day, or the nearest earlier one IMS published.
    pub date: NaiveDate,
    pub description: String,
    pub data_fetched_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CurrentConditions {
    pub location: LocationInfo,
    pub distance_km: Option<f64>,
    /// IMS's analysis of this hour at the location; missing when IMS has none for this hour.
    pub current_analysis: Option<serde_json::Value>,
    /// The latest reading of the nearest IMS weather station, with its distance. A station's
    /// reading is not proof of the weather at the location.
    pub nearest_station: Option<serde_json::Value>,
}

fn location_info(l: &Location) -> LocationInfo {
    let p = api::place(l);
    LocationInfo {
        id: l.location_meta_data.location_id,
        name: p.name,
        latitude: p.latitude,
        longitude: p.longitude,
        elevation_m: p.elevation,
    }
}

fn hour(p: &HourlyPoint) -> Hour {
    Hour {
        time: p.time,
        temperature_c: p.temperature,
        feels_like_c: p.feels_like,
        relative_humidity_pct: p.relative_humidity,
        wind_speed_kmh: p.wind_speed,
        wind_gust_kmh: p.wind_gust,
        wind_direction_deg: p.wind_direction,
        precipitation_mm: p.precipitation,
        precipitation_probability_pct: p.precipitation_probability,
        uv_index: p.uv_index,
        weather_code: p.weather_code,
        weather: crate::weather_code_to_str(p.weather_code),
        source: p.source,
    }
}

fn rain(hours: &[Hour]) -> RainSummary {
    RainSummary {
        total_mm: round(hours.iter().map(|h| h.precipitation_mm as f64).sum(), 1),
        max_probability_pct: hours
            .iter()
            .filter_map(|h| h.precipitation_probability_pct)
            .reduce(f32::max),
        first_wet_hour: hours
            .iter()
            .find(|h| h.precipitation_mm > 0.0)
            .map(|h| h.time),
    }
}

/// A place resolved against a snapshot.
struct Found<'a> {
    location: &'a Location,
    distance_km: Option<f64>,
}

/// Exact name, else a name that matches exactly one location, else nearest to coordinates.
fn find<'a>(snap: &'a Snapshot, place: &Place) -> Result<Found<'a>, String> {
    match (place.location.as_deref(), place.latitude, place.longitude) {
        (Some(name), _, _) if !name.trim().is_empty() => {
            if let Ok(location) = crate::find_location(name, &snap.data) {
                return Ok(Found {
                    location,
                    distance_km: None,
                });
            }
            match api::name_matches(&snap.data.location, name).as_slice() {
                [location] => Ok(Found {
                    location,
                    distance_km: None,
                }),
                [] => Err(format!(
                    "no IMS location matches {name:?}; use search_locations to find one"
                )),
                many => Err(format!(
                    "{name:?} matches {} locations: {}; give the full name",
                    many.len(),
                    many.iter()
                        .take(MAX_CANDIDATES)
                        .map(|l| l.location_meta_data.location_name_eng.trim())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
        (_, Some(lat), Some(lon)) => {
            let resolved = super::resolve(snap, super::LocationQuery::Coords(lat, lon))
                .map_err(|e| e.reason)?;
            Ok(Found {
                location: resolved.location,
                distance_km: resolved.distance_km.map(|d| round(d, 1)),
            })
        }
        _ => Err("give a location name, or both latitude and longitude".into()),
    }
}

fn warning(w: &crate::ims_json::Warning) -> Warning {
    Warning {
        alert_id: w.alert_id.clone(),
        severity: w.severity.clone(),
        color: w.color.clone(),
        warning_type: w.warning_type.clone(),
        valid_from: w.valid_from,
        valid_to: w.valid_to,
        text: w.text.clone(),
        text_he: w.text_he.clone(),
    }
}

impl WeatherMcp {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    /// The tools `tools/list` returns: name, description and input schema.
    pub fn tool_definitions() -> Vec<rmcp::model::Tool> {
        Self::tool_router().list_all()
    }

    /// The current snapshot, waiting for a refresh that is loading the first one. Like a page
    /// load, starts a background refresh when the data is older than the server's max age.
    async fn snapshot(&self) -> Result<Arc<Snapshot>, String> {
        let snap = match self.state.snapshot() {
            Some(snap) => snap,
            None => {
                drop(self.state.refresh_lock.lock().await);
                self.state
                    .snapshot()
                    .ok_or("the IMS forecast is not loaded yet; try again shortly")?
            }
        };
        self.state.revalidate_if_stale();
        Ok(snap)
    }
}

/// Each tool returns `Err` text as a tool error the agent sees (`isError: true`), not a
/// protocol error.
#[tool_router]
impl WeatherMcp {
    /// Find IMS forecast locations by English name. Prefix matches come first. Without a
    /// query, lists every location.
    #[tool(annotations(title = "Search IMS locations", read_only_hint = true))]
    async fn search_locations(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<Json<SearchResult>, String> {
        let snap = self.snapshot().await?;
        let limit = params.limit.unwrap_or(200);
        if !(1..=200).contains(&limit) {
            return Err("limit must be 1-200".into());
        }
        let matches = match params.query.as_deref().map(str::trim) {
            Some(q) if !q.is_empty() => api::name_matches(&snap.data.location, q),
            _ => snap.data.location.iter().collect(),
        };
        Ok(Json(SearchResult {
            total: matches.len(),
            locations: matches.into_iter().take(limit).map(location_info).collect(),
        }))
    }

    /// Hourly forecast for a place in Israel from the current hour on: temperature, feels-like,
    /// humidity, wind and gusts, rain amount and chance, UV and conditions, plus daily
    /// highs/lows and a rain summary. Answers "will it rain in Haifa tomorrow?".
    #[tool(annotations(title = "IMS forecast", read_only_hint = true))]
    async fn get_forecast(
        &self,
        Parameters(params): Parameters<ForecastParams>,
    ) -> Result<Json<Forecast>, String> {
        let hours = params.hours.unwrap_or(DEFAULT_HOURS);
        if !(1..=MAX_HOURS).contains(&hours) {
            return Err(format!("hours must be 1-{MAX_HOURS}"));
        }
        let snap = self.snapshot().await?;
        let found = find(&snap, &params.place)?;
        let index = snap
            .data
            .location
            .iter()
            .position(|l| std::ptr::eq(l, found.location))
            .expect("location comes from this snapshot");
        let now = self.state.now();
        let hourly: Vec<Hour> = snap.hourly[index]
            .iter()
            .filter(|p| p.time_utc() + Duration::hours(1) > now)
            .take(hours.into())
            .map(hour)
            .collect();
        if hourly.is_empty() {
            return Err(format!(
                "the loaded IMS forecast (downloaded {}) has no hours after now",
                snap.fetched_at
            ));
        }
        let today = now.with_timezone(&Jerusalem).date_naive();
        Ok(Json(Forecast {
            location: location_info(found.location),
            distance_km: found.distance_km,
            rain: rain(&hourly),
            hourly,
            daily: snap
                .daily(found.location.location_meta_data.location_id)
                .iter()
                .filter(|d| d.date >= today)
                .map(|d| Day {
                    date: d.date,
                    min_temp_c: d.min_temp,
                    max_temp_c: d.max_temp,
                    weather: d.weather_code.map(crate::weather_code_to_str),
                    uv_index_max: d.uv_index_max,
                })
                .collect(),
            data_fetched_at: snap.fetched_at,
        }))
    }

    /// IMS weather warnings (heat, storms, floods, sea, dust...) in effect now or later, for a
    /// place or for all of Israel. Each has its severity and English and Hebrew text.
    #[tool(annotations(title = "IMS warnings", read_only_hint = true))]
    async fn get_warnings(
        &self,
        Parameters(params): Parameters<WarningsParams>,
    ) -> Result<Json<Warnings>, String> {
        let snap = self.snapshot().await?;
        let now = self.state.now();
        let Some(all) = snap.extras.warnings.as_ref() else {
            return Err(
                "IMS warnings are not loaded (the server runs without IMS JSON, or IMS failed)"
                    .into(),
            );
        };
        let place = &params.place;
        let wants_place =
            place.location.is_some() || place.latitude.is_some() || place.longitude.is_some();
        let (location, warnings) = if wants_place {
            let found = find(&snap, place)?;
            let lid = found.location.location_meta_data.location_id;
            if snap
                .extras
                .regions
                .as_ref()
                .is_none_or(|r| !r.contains_key(&lid))
            {
                return Err(format!(
                    "IMS has no warning region for {}",
                    found.location.location_meta_data.location_name_eng.trim()
                ));
            }
            (
                Some(location_info(found.location)),
                snap.warnings_for(lid, now),
            )
        } else {
            (
                None,
                all.iter()
                    .filter(|w| w.is_current_or_upcoming(now))
                    .collect(),
            )
        };
        Ok(Json(Warnings {
            location,
            warnings: warnings.into_iter().map(warning).collect(),
            data_fetched_at: snap.extras.full_fetched_at.unwrap_or(snap.fetched_at),
        }))
    }

    /// The IMS forecaster's written forecast for all of Israel, in English.
    #[tool(annotations(title = "IMS written country forecast", read_only_hint = true))]
    async fn get_country_forecast(
        &self,
        Parameters(params): Parameters<CountryForecastParams>,
    ) -> Result<Json<CountryForecast>, String> {
        let snap = self.snapshot().await?;
        let date = params
            .date
            .unwrap_or_else(|| self.state.now().with_timezone(&Jerusalem).date_naive());
        let forecast = snap
            .country_forecast(date)
            .ok_or("the IMS written forecast is not loaded")?;
        Ok(Json(CountryForecast {
            date: forecast.date,
            description: forecast.description.clone(),
            data_fetched_at: snap.extras.full_fetched_at.unwrap_or(snap.fetched_at),
        }))
    }

    /// Conditions now: IMS's analysis of this hour for the place and the latest reading of
    /// the nearest IMS weather station. Asks IMS at most every few minutes.
    #[tool(annotations(title = "IMS current conditions", read_only_hint = true))]
    async fn get_current_conditions(
        &self,
        Parameters(place): Parameters<Place>,
    ) -> Result<Json<CurrentConditions>, String> {
        let snap = self.snapshot().await?;
        let found = find(&snap, &place)?;
        let meta = &found.location.location_meta_data;
        let (lat, lon) = match (place.latitude, place.longitude) {
            (Some(lat), Some(lon)) if found.distance_km.is_some() => (lat, lon),
            _ => (meta.display_lat as f64, meta.display_lon as f64),
        };
        let now = self.state.now();
        // Same on-demand path as /api/ims: throttled inside the store, cached copy on failure.
        let store = self.state.observations.clone();
        if let Ok(Err(error)) = tokio::task::spawn_blocking(move || store.refresh()).await {
            tracing::warn!(%error, "IMS station observation refresh failed");
        }
        let current_analysis = self
            .state
            .website
            .current_for(meta.location_id, now)
            .await
            .and_then(|a| serde_json::to_value(a).ok());
        Ok(Json(CurrentConditions {
            location: location_info(found.location),
            distance_km: found.distance_km,
            current_analysis,
            nearest_station: self
                .state
                .observations
                .nearest(lat, lon, now)
                .and_then(|o| serde_json::to_value(o).ok()),
        }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for WeatherMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("israel-weather-rs", env!("CARGO_PKG_VERSION"))
                    .with_title("Israel weather (IMS)"),
            )
            .with_instructions(INSTRUCTIONS)
    }
}

/// How `/mcp` on `weather serve` checks the `Host` header.
#[derive(Clone, Debug, Default)]
pub struct HttpOptions {
    /// Accepted `Host` values. Empty accepts any: the tools only read public forecast data
    /// that the rest of the API already serves to any origin.
    pub allowed_hosts: Vec<String>,
}

/// The Streamable HTTP endpoint: stateless, plain JSON responses, so it runs behind any
/// load balancer or CDN without sticky sessions.
pub fn http_service(
    state: AppState,
    opts: HttpOptions,
) -> rmcp::transport::streamable_http_server::StreamableHttpService<
    WeatherMcp,
    rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
> {
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None);
    let config = if opts.allowed_hosts.is_empty() {
        config.disable_allowed_hosts()
    } else {
        config.with_allowed_hosts(opts.allowed_hosts)
    };
    let server = WeatherMcp::new(state);
    StreamableHttpService::new(move || Ok(server.clone()), Arc::default(), config)
}

/// Serve the tools over stdin/stdout until the client disconnects.
pub async fn serve_stdio(state: AppState) -> Result<(), Box<dyn std::error::Error>> {
    use rmcp::ServiceExt;
    let running = WeatherMcp::new(state)
        .serve(rmcp::transport::stdio())
        .await?;
    running.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::*;

    fn server(state: AppState) -> WeatherMcp {
        WeatherMcp::new(state)
    }

    fn named(name: &str) -> Place {
        Place {
            location: Some(name.into()),
            ..Place::default()
        }
    }

    fn forecast_for(place: Place, hours: u16) -> ForecastParams {
        ForecastParams {
            place,
            hours: Some(hours),
        }
    }

    #[test]
    fn every_tool_is_read_only_with_schemas() {
        let tools = WeatherMcp::tool_router().list_all();
        let mut names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "get_country_forecast",
                "get_current_conditions",
                "get_forecast",
                "get_warnings",
                "search_locations"
            ]
        );
        for tool in &tools {
            let annotations = tool.annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(true), "{}", tool.name);
            assert!(tool.output_schema.is_some(), "{} output schema", tool.name);
            assert!(
                tool.description.as_deref().is_some_and(|d| d.len() > 20),
                "{} description",
                tool.name
            );
        }
    }

    #[tokio::test]
    async fn search_by_name_and_list_all() {
        let mcp = server(state_at(NOW));
        let Json(r) = mcp
            .search_locations(Parameters(SearchParams {
                query: Some("HAIFA".into()),
                limit: None,
            }))
            .await
            .unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(r.locations[0].name, "Haifa");

        let Json(all) = mcp
            .search_locations(Parameters(SearchParams {
                query: None,
                limit: Some(5),
            }))
            .await
            .unwrap();
        assert_eq!((all.total, all.locations.len()), (175, 5));
        assert_eq!(all.locations[0].name, "Jerusalem");

        for limit in [0, 201] {
            let params = SearchParams {
                query: None,
                limit: Some(limit),
            };
            assert!(mcp.search_locations(Parameters(params)).await.is_err());
        }
    }

    #[tokio::test]
    async fn forecast_starts_with_the_current_hour() {
        let mcp = server(state_at(NOW));
        let Json(f) = mcp
            .get_forecast(Parameters(forecast_for(named("tel aviv coast"), 12)))
            .await
            .unwrap();
        assert_eq!(f.location.name, "Tel Aviv Coast");
        assert_eq!(f.distance_km, None);
        assert_eq!(f.hourly.len(), 12);
        // NOW is 21:45 Israel time: the 21:00 hour is still under way.
        assert_eq!(f.hourly[0].time.to_rfc3339(), "2026-09-30T21:00:00+03:00");
        assert!(f.hourly.windows(2).all(|w| w[0].time < w[1].time));
        assert!(f.hourly.iter().all(|h| !h.weather.is_empty()));
        // IMS hourly JSON is loaded: rain chances and daily summaries from today.
        assert!(f.rain.max_probability_pct.is_some());
        assert_eq!(f.daily[0].date.to_string(), "2026-09-30");
        let total: f32 = f.hourly.iter().map(|h| h.precipitation_mm).sum();
        assert!((f.rain.total_mm - total as f64).abs() < 0.06);
        assert_eq!(
            f.rain.first_wet_hour,
            f.hourly
                .iter()
                .find(|h| h.precipitation_mm > 0.0)
                .map(|h| h.time)
        );
        assert_eq!(f.data_fetched_at.to_rfc3339(), "2026-09-30T18:45:00+00:00");
    }

    #[tokio::test]
    async fn forecast_by_coordinates_and_partial_name() {
        let mcp = server(state_at(NOW));
        let coords = Place {
            latitude: Some(32.08),
            longitude: Some(34.78),
            ..Place::default()
        };
        let Json(f) = mcp
            .get_forecast(Parameters(forecast_for(coords, 1)))
            .await
            .unwrap();
        assert_eq!(f.location.name, "Tel Aviv Coast");
        assert!(f.distance_km.unwrap() < 1.0);
        // A partial name that matches one location is enough.
        let Json(f) = mcp
            .get_forecast(Parameters(forecast_for(named("eila"), 1)))
            .await
            .unwrap();
        assert_eq!(f.location.name, "Eilat");
    }

    #[tokio::test]
    async fn forecast_rejects_bad_places_and_hours() {
        let mcp = server(state_at(NOW));
        let err = |place, hours| {
            let mcp = mcp.clone();
            async move {
                mcp.get_forecast(Parameters(forecast_for(place, hours)))
                    .await
                    .err()
                    .unwrap()
            }
        };
        let ambiguous = err(named("tel aviv"), 24).await;
        assert!(
            ambiguous.contains("Tel Aviv Coast") && ambiguous.contains("Tel Aviv - Yafo"),
            "{ambiguous}"
        );
        assert!(
            err(named("Atlantis"), 24)
                .await
                .contains("search_locations")
        );
        assert!(err(Place::default(), 24).await.contains("latitude"));
        let london = Place {
            latitude: Some(51.5),
            longitude: Some(-0.1),
            ..Place::default()
        };
        assert!(err(london, 24).await.contains("100 km"));
        for hours in [0, 169] {
            assert!(err(named("Eilat"), hours).await.contains("1-168"));
        }
        // After the forecast ends there is nothing to return.
        let late = server(state_at("2030-01-01T00:00:00Z"));
        let e = late
            .get_forecast(Parameters(forecast_for(named("Eilat"), 24)))
            .await
            .err()
            .unwrap();
        assert!(e.contains("no hours after now"), "{e}");
    }

    #[tokio::test]
    async fn xml_only_forecast_says_what_is_missing() {
        let mcp = server(xml_state_at(NOW));
        let Json(f) = mcp
            .get_forecast(Parameters(forecast_for(named("Haifa"), 24)))
            .await
            .unwrap();
        assert!(f.daily.is_empty());
        assert_eq!(f.rain.max_probability_pct, None);
        assert!(f.hourly.iter().any(|h| h.source == Source::Interpolated));
        let warnings = mcp
            .get_warnings(Parameters(WarningsParams::default()))
            .await
            .err()
            .unwrap();
        assert!(warnings.contains("not loaded"), "{warnings}");
        let country = mcp
            .get_country_forecast(Parameters(CountryForecastParams::default()))
            .await
            .err()
            .unwrap();
        assert!(country.contains("not loaded"), "{country}");
    }

    #[tokio::test]
    async fn warnings_for_israel_and_for_a_place() {
        let mcp = server(state_at(NOW));
        let Json(all) = mcp
            .get_warnings(Parameters(WarningsParams::default()))
            .await
            .unwrap();
        assert!(all.location.is_none());
        assert!(!all.warnings.is_empty());
        assert!(
            all.warnings
                .iter()
                .all(|w| w.valid_to > NOW.parse::<DateTime<Utc>>().unwrap())
        );

        let Json(tlv) = mcp
            .get_warnings(Parameters(WarningsParams {
                place: named("Tel Aviv - Yafo"),
            }))
            .await
            .unwrap();
        assert_eq!(tlv.location.unwrap().name, "Tel Aviv - Yafo");
        assert!(!tlv.warnings.is_empty());
        assert!(tlv.warnings.len() <= all.warnings.len());
        assert!(!tlv.warnings[0].warning_type.is_empty());
    }

    #[tokio::test]
    async fn country_forecast_for_today_or_earlier() {
        let mcp = server(state_at(NOW));
        let Json(today) = mcp
            .get_country_forecast(Parameters(CountryForecastParams::default()))
            .await
            .unwrap();
        assert!(!today.description.is_empty());
        assert!(today.date <= "2026-09-30".parse().unwrap());
    }

    #[tokio::test]
    async fn current_conditions_resolve_the_place() {
        let mcp = server(state_at(NOW));
        let Json(c) = mcp
            .get_current_conditions(Parameters(named("Jerusalem")))
            .await
            .unwrap();
        assert_eq!(c.location.name, "Jerusalem");
        assert!(
            mcp.get_current_conditions(Parameters(Place::default()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn tool_calls_wait_for_the_first_download() {
        let state = AppState::new(crate::server::DEFAULT_SCHEDULE, Arc::new(Utc::now));
        let mcp = server(state.clone());
        let guard = state.refresh_lock.lock().await;
        let call = tokio::spawn({
            let mcp = mcp.clone();
            async move {
                mcp.search_locations(Parameters(SearchParams::default()))
                    .await
            }
        });
        tokio::task::yield_now().await;
        state.set_snapshot(Snapshot::new(
            crate::parse_forecast(FIXTURE).unwrap(),
            state.now(),
        ));
        drop(guard);
        let Json(r) = call.await.unwrap().unwrap();
        assert_eq!(r.total, 175);

        // With nothing loaded and no refresh running, the call fails rather than hangs.
        let empty = server(AppState::new(
            crate::server::DEFAULT_SCHEDULE,
            Arc::new(Utc::now),
        ));
        let e = empty
            .search_locations(Parameters(SearchParams::default()))
            .await
            .err()
            .unwrap();
        assert!(e.contains("not loaded yet"), "{e}");
    }

    async fn post(router: axum::Router, body: serde_json::Value) -> (u16, serde_json::Value) {
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let response = router
            .oneshot(
                axum::http::Request::post("/mcp")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("host", "weather.example.com")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        (
            status,
            serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)),
        )
    }

    fn rpc(id: u32, method: &str, params: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    #[tokio::test]
    async fn streamable_http_endpoint() {
        let router = crate::server::router(state_at(NOW));
        let (status, init) = post(
            router.clone(),
            rpc(
                1,
                "initialize",
                serde_json::json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"}
                }),
            ),
        )
        .await;
        assert_eq!(status, 200, "{init}");
        assert_eq!(init["result"]["serverInfo"]["name"], "israel-weather-rs");
        assert!(init["result"]["capabilities"]["tools"].is_object());

        let (status, call) = post(
            router,
            rpc(
                2,
                "tools/call",
                serde_json::json!({
                    "name": "get_forecast",
                    "arguments": {"location": "Jerusalem", "hours": 3}
                }),
            ),
        )
        .await;
        assert_eq!(status, 200, "{call}");
        let result = &call["result"];
        assert_eq!(result["isError"], false, "{call}");
        assert_eq!(result["structuredContent"]["location"]["name"], "Jerusalem");
        assert_eq!(
            result["structuredContent"]["hourly"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[tokio::test]
    async fn http_host_allow_list_and_opt_out() {
        let init = rpc(
            1,
            "initialize",
            serde_json::json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }),
        );
        let only_localhost = crate::server::router_with_mcp(
            state_at(NOW),
            Some(HttpOptions {
                allowed_hosts: vec!["localhost".into()],
            }),
        );
        let (status, _) = post(only_localhost, init.clone()).await;
        assert_eq!(status, 403);
        let without = crate::server::router_with_mcp(state_at(NOW), None);
        let (status, _) = post(without, init).await;
        assert_ne!(status, 200);
    }
}
