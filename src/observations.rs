//! Independent IMS automatic-station observations. Forecast data is never modified.
//! IMS timestamps in the ten-minute XML are fixed winter time (UTC+02:00).
//! See <https://ims.gov.il/en/CurrentDataXML> and the station catalog used by
//! <https://ims.gov.il/en/stations>. XML station numbers are Envista IDs, not forecast LIDs.
#![deny(clippy::as_conversions, clippy::disallowed_methods)]

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use weather_api::ims::{NearbyObservation, StationObservation};

use crate::Error;
use crate::live::LiveHost;
use crate::services::{Clock, Fs, Http};

const MAX_BODY: u64 = 16 * 1024 * 1024;
const REFRESH_TTL: Duration = Duration::from_secs(300);
const CATALOG_TTL: Duration = Duration::from_secs(24 * 3600);
/// IMS stamps observations in winter time all year.
const WINTER_OFFSET: chrono::Duration = chrono::Duration::hours(2);

#[derive(Deserialize)]
struct Document {
    #[serde(rename = "Observation", default)]
    observations: Vec<RawObservation>,
}

#[derive(Deserialize)]
struct RawObservation {
    stn_name: String,
    stn_num: i32,
    time_obs: String,
    #[serde(rename = "Rain", default)]
    rain: Option<String>,
    #[serde(rename = "TD", default)]
    temperature: Option<String>,
    #[serde(rename = "RH", default)]
    humidity: Option<String>,
    #[serde(rename = "WS", default)]
    wind: Option<String>,
}

#[derive(Clone)]
struct Station {
    name: String,
    latitude: f64,
    longitude: f64,
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v| v.is_finite())
}

/// A station ID as IMS sends it: a whole, positive number that may be quoted.
#[expect(
    clippy::as_conversions,
    reason = "no fallible f64 to i32 conversion in std; range and fraction are checked first"
)]
fn station_id(value: &Value) -> Option<i32> {
    let id = number(value)?;
    (id > 0.0 && id <= f64::from(i32::MAX) && id.fract() == 0.0).then_some(id as i32)
}

fn catalog(value: &Value) -> Option<HashMap<i32, Station>> {
    let auto = value.pointer("/data/full_stations/auto")?.as_object()?;
    let mut stations = HashMap::new();
    for record in auto.values() {
        if number(&record["active"]) != Some(1.0) {
            continue;
        }
        let (Some(id), Some(lat), Some(lon), Some(name)) = (
            station_id(&record["envista_id"]),
            number(&record["lat"]),
            number(&record["lon"]),
            record["name"].as_str(),
        ) else {
            continue;
        };
        if !valid_coordinates(lat, lon) || name.trim().is_empty() {
            continue;
        }
        stations.insert(
            id,
            Station {
                name: name.trim().to_owned(),
                latitude: lat,
                longitude: lon,
            },
        );
    }
    (!stations.is_empty()).then_some(stations)
}

fn valid_coordinates(lat: f64, lon: f64) -> bool {
    (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)
}

fn measurement(value: Option<String>, min: f64, max: f64) -> Option<f64> {
    let number = value?.trim().parse::<f64>().ok()?;
    (min..=max).contains(&number).then_some(number)
}

fn parse(xml: &str, stations: &HashMap<i32, Station>) -> Result<Vec<StationObservation>, Error> {
    let document: Document = serde_xml_rs::from_str(xml)?;
    let mut rows = Vec::new();
    for row in document.observations {
        let Some(station) = stations.get(&row.stn_num) else {
            continue;
        };
        // Guard against a changed ID mapping: never place a measurement at another station.
        if !station.name.eq_ignore_ascii_case(row.stn_name.trim()) {
            continue;
        }
        let Ok(local) = NaiveDateTime::parse_from_str(&row.time_obs, "%Y-%m-%dT%H:%M:%S") else {
            continue;
        };
        rows.push(StationObservation {
            station_id: row.stn_num,
            station_name: station.name.clone(),
            latitude: station.latitude,
            longitude: station.longitude,
            observed_at: local.and_utc() - WINTER_OFFSET,
            rain_mm_10min: measurement(row.rain, 0.0, 200.0),
            temperature_c: measurement(row.temperature, -40.0, 65.0),
            relative_humidity_pct: measurement(row.humidity, 0.0, 100.0),
            wind_kmh: measurement(row.wind, 0.0, 100.0).map(|v| v * 3.6),
        });
    }
    if rows.is_empty() {
        return Err(Error::Json("no matched IMS station observations".into()));
    }
    Ok(rows)
}

fn distance_km(lat: f64, lon: f64, other_lat: f64, other_lon: f64) -> f64 {
    let a = ((other_lat - lat).to_radians() / 2.0).sin().powi(2)
        + lat.to_radians().cos()
            * other_lat.to_radians().cos()
            * ((other_lon - lon).to_radians() / 2.0).sin().powi(2);
    6371.0 * 2.0 * a.clamp(0.0, 1.0).sqrt().asin()
}

/// Nearest geographically eligible station, latest sample; never select by whether it rained.
/// A missing measurement stays missing. A dry station is not proof the requested location is dry.
pub fn nearest(
    rows: &[StationObservation],
    lat: f64,
    lon: f64,
    now: DateTime<Utc>,
) -> Option<NearbyObservation> {
    if !valid_coordinates(lat, lon) {
        return None;
    }
    rows.iter()
        .filter(|row| valid_coordinates(row.latitude, row.longitude))
        .map(|row| NearbyObservation {
            distance_km: distance_km(lat, lon, row.latitude, row.longitude),
            station: row.clone(),
        })
        .filter(|row| row.is_fresh(now))
        .min_by(|a, b| {
            a.distance_km
                .total_cmp(&b.distance_km)
                .then_with(|| b.station.observed_at.cmp(&a.station.observed_at))
                .then_with(|| a.station.station_id.cmp(&b.station.station_id))
        })
}

fn save(host: &impl Fs, path: &Path, value: &impl Serialize) -> Result<(), Error> {
    Ok(host.replace(path, &serde_json::to_vec(value)?)?)
}

/// One instance for the server, or one per embedded client. Persist validated data and
/// throttle bulk refreshes. Readers never wait for a network request to complete.
pub struct ObservationStore {
    dir: PathBuf,
    origin: String,
    offline: bool,
    key: String,
    /// [`Clock::monotonic`] time of the last refresh, successful or not.
    last_attempt: Mutex<Option<Duration>>,
    rows: RwLock<Vec<StationObservation>>,
}

impl ObservationStore {
    pub fn new(dir: PathBuf, base: &str, offline: bool) -> Self {
        let base = base.trim_end_matches('/');
        let origin = base
            .strip_suffix("/en")
            .or_else(|| base.strip_suffix("/he"))
            .unwrap_or(base)
            .to_owned();
        let mut hash = DefaultHasher::new();
        origin.hash(&mut hash);
        Self {
            dir,
            origin,
            offline,
            key: format!("{:016x}", hash.finish()),
            last_attempt: Mutex::default(),
            rows: RwLock::default(),
        }
    }

    fn path(&self, kind: &str) -> PathBuf {
        self.dir.join(format!(
            "israel-weather-rs-observations-{}-{kind}.json",
            self.key
        ))
    }

    fn stations(&self, host: &(impl Fs + Clock + Http)) -> Option<HashMap<i32, Station>> {
        let path = self.path("stations");
        let file = host.read(&path, MAX_BODY).ok();
        let fresh = file
            .as_ref()
            .and_then(|f| host.wall().duration_since(f.modified?).ok())
            .is_some_and(|age| age < CATALOG_TTL);
        let cached = file
            .and_then(|f| serde_json::from_slice::<Value>(&f.bytes).ok())
            .and_then(|value| catalog(&value));
        if fresh && cached.is_some() {
            return cached;
        }
        let url = format!("{}/en/climate_stations_page", self.origin);
        let downloaded = host.get(&url, MAX_BODY).ok().and_then(|bytes| {
            let value = serde_json::from_slice::<Value>(&bytes).ok()?;
            let stations = catalog(&value)?;
            if let Err(error) = save(host, &path, &value) {
                tracing::warn!(%error, "could not persist IMS station catalog");
            }
            Some(stations)
        });
        downloaded.or(cached)
    }

    /// Download the latest observations, at most once every five minutes. Failed attempts count.
    pub fn refresh(&self) -> Result<(), Error> {
        self.refresh_with(&LiveHost)
    }

    fn refresh_with(&self, host: &(impl Fs + Clock + Http)) -> Result<(), Error> {
        let mut attempt = self.last_attempt.lock().unwrap_or_else(|e| e.into_inner());
        let now = host.monotonic();
        if attempt.is_some_and(|last| now.saturating_sub(last) < REFRESH_TTL) {
            return Ok(());
        }
        *attempt = Some(now);
        let path = self.path("samples");
        if let Some(rows) = host
            .read(&path, MAX_BODY)
            .ok()
            .and_then(|f| serde_json::from_slice::<Vec<StationObservation>>(&f.bytes).ok())
            .filter(|rows| !rows.is_empty())
        {
            let mut current = self.rows.write().unwrap_or_else(|e| e.into_inner());
            if current.is_empty() {
                *current = rows;
            }
        }
        if self.offline {
            return Ok(());
        }
        let stations = self
            .stations(host)
            .ok_or_else(|| Error::Json("IMS station catalog unavailable".into()))?;
        let url = format!(
            "{}/sites/default/files/ims_data/xml_files/imslasthour.xml",
            self.origin
        );
        let bytes = host.get(&url, MAX_BODY)?;
        let xml = std::str::from_utf8(&bytes).map_err(|e| Error::Json(e.to_string()))?;
        let rows = parse(xml, &stations)?;
        if let Err(error) = save(host, &path, &rows) {
            tracing::warn!(%error, "could not persist IMS station observations");
        }
        *self.rows.write().unwrap_or_else(|e| e.into_inner()) = rows;
        Ok(())
    }

    pub fn nearest(&self, lat: f64, lon: f64, now: DateTime<Utc>) -> Option<NearbyObservation> {
        let rows = self.rows.read().unwrap_or_else(|e| e.into_inner());
        nearest(&rows, lat, lon, now)
    }
}

#[cfg(test)]
mod tests;
