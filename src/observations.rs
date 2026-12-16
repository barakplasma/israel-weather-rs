//! Independent IMS automatic-station observations. Forecast data is never modified.
//! IMS timestamps in the ten-minute XML are fixed winter time (UTC+02:00).
//! See <https://ims.gov.il/en/CurrentDataXML> and the station catalog used by
//! <https://ims.gov.il/en/stations>. XML station numbers are Envista IDs, not forecast LIDs.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::Value;
use weather_api::ims::{NearbyObservation, StationObservation};

use crate::{Error, ims_website::WebsiteStore};

const MAX_BODY: u64 = 16 * 1024 * 1024;
const REFRESH_TTL: Duration = Duration::from_secs(300);
const CATALOG_TTL: Duration = Duration::from_secs(24 * 3600);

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

fn catalog(value: &Value) -> Option<HashMap<i32, Station>> {
    let auto = value.pointer("/data/full_stations/auto")?.as_object()?;
    let mut stations = HashMap::new();
    for record in auto.values() {
        if number(&record["active"]) != Some(1.0) {
            continue;
        }
        let (Some(id), Some(lat), Some(lon), Some(name)) = (
            number(&record["envista_id"]),
            number(&record["lat"]),
            number(&record["lon"]),
            record["name"].as_str(),
        ) else {
            continue;
        };
        if id <= 0.0
            || id.fract() != 0.0
            || id > i32::MAX as f64
            || !valid_coordinates(lat, lon)
            || name.trim().is_empty()
        {
            continue;
        }
        stations.insert(
            id as i32,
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
    let offset = FixedOffset::east_opt(2 * 3600).unwrap();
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
        let Some(time) = offset.from_local_datetime(&local).single() else {
            continue;
        };
        rows.push(StationObservation {
            station_id: row.stn_num,
            station_name: station.name.clone(),
            latitude: station.latitude,
            longitude: station.longitude,
            observed_at: time.with_timezone(&Utc),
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

fn read_file(path: &Path) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_BODY + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() as u64 <= MAX_BODY).then_some(data)
}

fn download(url: &str) -> Result<Vec<u8>, Error> {
    static CLIENT: std::sync::OnceLock<reqwest::blocking::Client> = std::sync::OnceLock::new();
    let client = match CLIENT.get() {
        Some(client) => client.clone(),
        None => {
            let built = crate::http::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()?;
            CLIENT.get_or_init(|| built).clone()
        }
    };
    let mut data = Vec::new();
    client
        .get(url)
        .send()?
        .error_for_status()?
        .take(MAX_BODY + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_BODY {
        return Err(Error::Json("IMS observation response too large".into()));
    }
    Ok(data)
}

/// One instance for the server, or one per embedded client. Persist validated data and
/// throttle bulk refreshes. Readers never wait for a network request to complete.
pub struct ObservationStore {
    dir: PathBuf,
    origin: String,
    offline: bool,
    key: String,
    last_attempt: Mutex<Option<Instant>>,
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

    fn stations(&self) -> Option<HashMap<i32, Station>> {
        let path = self.path("stations");
        let cached = read_file(&path)
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
            .and_then(|value| catalog(&value));
        let fresh = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < CATALOG_TTL);
        if self.offline || (fresh && cached.is_some()) {
            return cached;
        }
        let url = format!("{}/en/climate_stations_page", self.origin);
        let result = download(&url)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| {
                let stations = catalog(&value)?;
                if let Err(error) = WebsiteStore::save(&path, &value) {
                    tracing::warn!(%error, "could not persist IMS station catalog");
                }
                Some(stations)
            });
        result.or(cached)
    }

    pub fn refresh(&self) -> Result<(), Error> {
        let mut attempt = self.last_attempt.lock().unwrap_or_else(|e| e.into_inner());
        if attempt.is_some_and(|t| t.elapsed() < REFRESH_TTL) {
            return Ok(());
        }
        *attempt = Some(Instant::now());
        let path = self.path("samples");
        if let Some(rows) = read_file(&path)
            .and_then(|bytes| serde_json::from_slice::<Vec<StationObservation>>(&bytes).ok())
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
            .stations()
            .ok_or_else(|| Error::Json("IMS station catalog unavailable".into()))?;
        let url = format!(
            "{}/sites/default/files/ims_data/xml_files/imslasthour.xml",
            self.origin
        );
        let bytes = download(&url)?;
        let xml = std::str::from_utf8(&bytes).map_err(|e| Error::Json(e.to_string()))?;
        let rows = parse(xml, &stations)?;
        if let Err(error) = WebsiteStore::save(&path, &serde_json::to_value(&rows)?) {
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
mod tests {
    use super::*;
    use serde_json::json;

    const XML: &str = r#"<RealTimeData>
      <HebrewVariablesNames><Rain>Rain</Rain></HebrewVariablesNames>
      <Observation><stn_name>TEL AVIV COAST</stn_name><stn_num>178</stn_num><time_obs>2026-11-29T17:30:00</time_obs><Rain>2.4</Rain><TD>20.1</TD><RH>84</RH><WS>2</WS></Observation>
      <Observation><stn_name>TEL AVIV COAST</stn_name><stn_num>178</stn_num><time_obs>2026-11-29T17:40:00</time_obs><Rain>1.2</Rain><TD/><RH>-999</RH><WS>3</WS></Observation>
      <Observation><stn_name>BET DAGAN</stn_name><stn_num>54</stn_num><time_obs>2026-11-29T17:40:00</time_obs><Rain>0</Rain></Observation>
      <Observation><stn_name>WRONG NAME</stn_name><stn_num>178</stn_num><time_obs>2026-11-29T17:50:00</time_obs><Rain>5</Rain></Observation>
    </RealTimeData>"#;

    fn rows() -> Vec<StationObservation> {
        let metadata = json!({"data":{"full_stations":{"auto":{
            "s-83":{"sid":"83","envista_id":"178","active":"1","name":"Tel Aviv Coast","lat":"32.058","lon":"34.7588"},
            "s-26":{"sid":"26","envista_id":"54","active":"1","name":"Bet Dagan","lat":"32.007","lon":"34.814"}
        }}}});
        parse(XML, &catalog(&metadata).unwrap()).unwrap()
    }

    #[test]
    fn parses_realistic_shape_and_uses_envista_id_and_fixed_offset() {
        let rows = rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[1].observed_at.to_rfc3339(),
            "2026-11-29T15:40:00+00:00"
        );
        assert_eq!(rows[1].rain_mm_10min, Some(1.2));
        assert_eq!(rows[1].temperature_c, None);
        assert_eq!(rows[1].relative_humidity_pct, None);
        assert!((rows[1].wind_kmh.unwrap() - 10.8).abs() < 1e-9);
        assert_eq!(rows[2].rain_mm_10min, Some(0.0));
    }

    #[test]
    fn chooses_nearest_latest_not_rainiest_and_rejects_stale_or_distant() {
        let rows = rows();
        let now = DateTime::parse_from_rfc3339("2026-11-29T16:05:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let coast = nearest(&rows, 32.0686, 34.8078, now).unwrap();
        assert_eq!(coast.station.station_id, 178);
        assert!(coast.rain_observed());
        assert_eq!(coast.station.rain_mm_10min, Some(1.2));
        let dry = nearest(&rows, 32.007, 34.814, now).unwrap();
        assert_eq!(dry.station.station_id, 54);
        assert!(!dry.rain_observed());
        assert!(nearest(&rows, 31.0, 35.0, now).is_none());
        assert!(nearest(&rows, 32.0686, 34.8078, now + chrono::Duration::minutes(30)).is_none());
        assert!(nearest(&rows, 32.0686, 34.8078, now - chrono::Duration::hours(1)).is_none());
    }
}
