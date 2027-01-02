//! Open-Meteo compatible `/v1/forecast`.
//!
//! Supports the commonly used subset of <https://open-meteo.com/en/docs>:
//! `latitude`, `longitude`, `hourly`, `daily`, `current`, `current_weather`, `timezone`
//! (`GMT`/`UTC`, `auto`, or any IANA name), `timeformat` (`iso8601`/`unixtime`),
//! `forecast_days`, `past_days`, `temperature_unit`, `wind_speed_unit` and `precipitation_unit`.
//! Hours outside the IMS forecast range are returned as `null`, like Open-Meteo does for
//! missing data. Returned latitude/longitude/elevation are those of the IMS location used.

use std::collections::HashMap;
use std::str::FromStr;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Offset, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use serde_json::{Number, Value, json};

use weather_api::ims_website::{CurrentAnalysis, Scalar};
use weather_api::openmeteo::{
    self as om, Current, CurrentWeather, DailyVar, HourlyVar, Series, Time,
};

use super::codes::{is_day, wmo_code};
use super::{ApiError, AppState, LocationQuery, resolve, round};
use crate::hourly::HourlyPoint;
use crate::ims_json::DailySummary;

const MAX_FORECAST_DAYS: u32 = 16;
const MAX_PAST_DAYS: u32 = 92;

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct Params {
    latitude: Option<f64>,
    longitude: Option<f64>,
    hourly: Option<String>,
    daily: Option<String>,
    current: Option<String>,
    current_weather: Option<bool>,
    timezone: Option<String>,
    timeformat: Option<String>,
    forecast_days: Option<u32>,
    past_days: Option<u32>,
    temperature_unit: Option<String>,
    wind_speed_unit: Option<String>,
    /// Pre-2023 spelling, still accepted by Open-Meteo.
    windspeed_unit: Option<String>,
    precipitation_unit: Option<String>,
}

#[derive(Clone, Copy)]
enum WindUnit {
    Kmh,
    Ms,
    Mph,
    Kn,
}

#[derive(Clone, Copy)]
struct Units {
    fahrenheit: bool,
    wind: WindUnit,
    inch: bool,
}

impl Units {
    fn parse(p: &Params) -> Result<Self, ApiError> {
        let fahrenheit = match p.temperature_unit.as_deref().unwrap_or("celsius") {
            "celsius" => false,
            "fahrenheit" => true,
            other => {
                return Err(ApiError::bad_request(format!(
                    "Invalid temperature_unit {other}"
                )));
            }
        };
        let wind_param = p.wind_speed_unit.as_deref().or(p.windspeed_unit.as_deref());
        let wind = match wind_param.unwrap_or("kmh") {
            "kmh" => WindUnit::Kmh,
            "ms" => WindUnit::Ms,
            "mph" => WindUnit::Mph,
            "kn" => WindUnit::Kn,
            other => {
                return Err(ApiError::bad_request(format!(
                    "Invalid wind_speed_unit {other}"
                )));
            }
        };
        let inch = match p.precipitation_unit.as_deref().unwrap_or("mm") {
            "mm" => false,
            "inch" => true,
            other => {
                return Err(ApiError::bad_request(format!(
                    "Invalid precipitation_unit {other}"
                )));
            }
        };
        Ok(Self {
            fahrenheit,
            wind,
            inch,
        })
    }

    fn temp(&self, c: f32) -> f64 {
        let c = c as f64;
        round(
            if self.fahrenheit {
                c * 9.0 / 5.0 + 32.0
            } else {
                c
            },
            1,
        )
    }

    fn temp_unit(&self) -> &'static str {
        if self.fahrenheit { "°F" } else { "°C" }
    }

    /// IMS wind speed is km/h.
    fn wind(&self, kmh: f32) -> f64 {
        let kmh = kmh as f64;
        round(
            match self.wind {
                WindUnit::Kmh => kmh,
                WindUnit::Ms => kmh / 3.6,
                WindUnit::Mph => kmh / 1.609_344,
                WindUnit::Kn => kmh / 1.852,
            },
            1,
        )
    }

    fn wind_unit(&self) -> &'static str {
        match self.wind {
            WindUnit::Kmh => "km/h",
            WindUnit::Ms => "m/s",
            WindUnit::Mph => "mp/h",
            WindUnit::Kn => "kn",
        }
    }

    fn precip(&self, mm: f32) -> f64 {
        let mm = mm as f64;
        if self.inch {
            round(mm / 25.4, 3)
        } else {
            round(mm, 2)
        }
    }

    fn precip_unit(&self) -> &'static str {
        if self.inch { "inch" } else { "mm" }
    }
}

/// How this server computes each variable from IMS data.
trait HourlyCalc {
    fn unit(self, u: &Units) -> &'static str;
    fn value(self, p: &HourlyPoint, u: &Units, lat: f64, lon: f64) -> Value;
}

impl HourlyCalc for HourlyVar {
    fn unit(self, u: &Units) -> &'static str {
        match self {
            Self::Temperature | Self::DewPoint | Self::ApparentTemperature => u.temp_unit(),
            Self::RelativeHumidity => "%",
            Self::Precipitation | Self::Rain => u.precip_unit(),
            Self::Snowfall => {
                if u.inch {
                    "inch"
                } else {
                    "cm"
                }
            }
            Self::Showers => u.precip_unit(),
            Self::WeatherCode => "wmo code",
            Self::ImsWeatherCode => "ims code",
            Self::WindSpeed | Self::WindGusts => u.wind_unit(),
            Self::WindDirection => "°",
            Self::PrecipitationProbability => "%",
            Self::UvIndex | Self::IsDay => "",
        }
    }

    fn value(self, p: &HourlyPoint, u: &Units, lat: f64, lon: f64) -> Value {
        match self {
            Self::Temperature => json!(u.temp(p.temperature)),
            Self::RelativeHumidity => json!(p.relative_humidity.round() as i64),
            Self::DewPoint => json!(u.temp(p.dew_point)),
            Self::ApparentTemperature => json!(u.temp(p.feels_like)),
            Self::Precipitation | Self::Rain => json!(u.precip(p.precipitation)),
            // IMS does not split these out.
            Self::Showers | Self::Snowfall => json!(0.0),
            Self::WeatherCode => json!(wmo_code(p.weather_code)),
            Self::ImsWeatherCode => json!(p.weather_code),
            Self::WindSpeed => json!(u.wind(p.wind_speed)),
            Self::WindDirection => json!(p.wind_direction.round() as i64),
            Self::UvIndex => p
                .uv_index
                .map_or(Value::Null, |v| json!(round(v as f64, 2))),
            Self::IsDay => json!(is_day(lat, lon, p.time_utc()) as u8),
            // Only the IMS hourly JSON has these; null for interpolated XML hours.
            Self::PrecipitationProbability => p
                .precipitation_probability
                .map_or(Value::Null, |v| json!(v.round() as i64)),
            Self::WindGusts => p.wind_gust.map_or(Value::Null, |v| json!(u.wind(v))),
        }
    }
}

trait DailyCalc {
    fn unit(self, u: &Units) -> &'static str;
    fn value(self, day: &[&HourlyPoint], ims: Option<&DailySummary>, u: &Units) -> Value;
}

impl DailyCalc for DailyVar {
    fn unit(self, u: &Units) -> &'static str {
        match self {
            Self::TemperatureMax | Self::TemperatureMin | Self::ApparentMax | Self::ApparentMin => {
                u.temp_unit()
            }
            Self::PrecipitationSum => u.precip_unit(),
            Self::PrecipitationHours => "h",
            Self::WeatherCode => "wmo code",
            Self::ImsWeatherCode => "ims code",
            Self::WindSpeedMax | Self::WindGustsMax => u.wind_unit(),
            Self::WindDirectionDominant => "°",
            Self::PrecipitationProbabilityMax => "%",
            Self::UvIndexMax => "",
        }
    }

    // `ims` is IMS's own daily summary, passed only when the requested days are Israel days.
    fn value(self, day: &[&HourlyPoint], ims: Option<&DailySummary>, u: &Units) -> Value {
        if day.is_empty() {
            return Value::Null;
        }
        let max = |f: fn(&HourlyPoint) -> f32| day.iter().map(|p| f(p)).fold(f32::MIN, f32::max);
        let min = |f: fn(&HourlyPoint) -> f32| day.iter().map(|p| f(p)).fold(f32::MAX, f32::min);
        let max_opt =
            |f: fn(&HourlyPoint) -> Option<f32>| day.iter().filter_map(|p| f(p)).reduce(f32::max);
        match self {
            Self::TemperatureMax => json!(
                u.temp(
                    ims.and_then(|d| d.max_temp)
                        .unwrap_or_else(|| max(|p| p.temperature))
                )
            ),
            Self::TemperatureMin => json!(
                u.temp(
                    ims.and_then(|d| d.min_temp)
                        .unwrap_or_else(|| min(|p| p.temperature))
                )
            ),
            Self::PrecipitationProbabilityMax => max_opt(|p| p.precipitation_probability)
                .map_or(Value::Null, |v| json!(v.round() as i64)),
            Self::WindGustsMax => {
                max_opt(|p| p.wind_gust).map_or(Value::Null, |v| json!(u.wind(v)))
            }
            Self::ApparentMax => json!(u.temp(max(|p| p.feels_like))),
            Self::ApparentMin => json!(u.temp(min(|p| p.feels_like))),
            Self::PrecipitationSum => json!(u.precip(day.iter().map(|p| p.precipitation).sum())),
            Self::PrecipitationHours => {
                json!(day.iter().filter(|p| p.precipitation > 0.0).count())
            }
            Self::WeatherCode => json!(day.iter().map(|p| wmo_code(p.weather_code)).max()),
            // IMS's own daily code, else the day's most frequent hourly code.
            Self::ImsWeatherCode => json!(ims.and_then(|d| d.weather_code).or_else(|| {
                let mut counts: HashMap<i32, usize> = HashMap::new();
                for p in day {
                    *counts.entry(p.weather_code).or_default() += 1;
                }
                counts
                    .into_iter()
                    .max_by_key(|&(code, n)| (n, code))
                    .map(|(code, _)| code)
            })),
            Self::WindSpeedMax => json!(u.wind(max(|p| p.wind_speed))),
            Self::WindDirectionDominant => {
                // Speed-weighted vector mean of the wind direction.
                let (x, y) = day.iter().fold((0.0f64, 0.0f64), |(x, y), p| {
                    let r = (p.wind_direction as f64).to_radians();
                    let w = p.wind_speed as f64;
                    (x + w * r.sin(), y + w * r.cos())
                });
                json!(x.atan2(y).to_degrees().rem_euclid(360.0).round() as i64)
            }
            Self::UvIndexMax => ims
                .and_then(|d| d.uv_index_max)
                .or_else(|| max_opt(|p| p.uv_index_max.or(p.uv_index)))
                .map_or(Value::Null, |v| json!(round(v as f64, 2))),
        }
    }
}

fn split_list(s: &Option<String>) -> Vec<&str> {
    s.as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect()
}

fn parse_vars<T>(
    s: &Option<String>,
    parse: fn(&str) -> Option<T>,
) -> Result<Vec<(&str, T)>, ApiError> {
    split_list(s)
        .into_iter()
        .map(|name| {
            parse(name).map(|v| (name, v)).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "Cannot initialize WeatherVariable from invalid String value {name}"
                ))
            })
        })
        .collect()
}

/// Resolve the `timezone` parameter; returns the zone and the name to echo back.
fn parse_timezone(tz: Option<&str>) -> Result<(Tz, String), ApiError> {
    match tz.unwrap_or("GMT") {
        "" | "GMT" | "UTC" => Ok((chrono_tz::UTC, "GMT".into())),
        // All IMS locations are in Israel.
        "auto" => Ok((chrono_tz::Asia::Jerusalem, "Asia/Jerusalem".into())),
        name => Tz::from_str(name)
            .map(|tz| (tz, name.to_string()))
            .map_err(|_| ApiError::bad_request(format!("Invalid timezone {name}"))),
    }
}

fn local_midnight(tz: Tz, date: NaiveDate) -> DateTime<Utc> {
    let naive = date.and_time(NaiveTime::MIN);
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|t| t.with_timezone(&Utc))
        // Midnight skipped by a DST jump: the day starts one hour later.
        .unwrap_or_else(|| {
            tz.from_local_datetime(&(naive + Duration::hours(1)))
                .earliest()
                .map_or_else(|| Utc.from_utc_datetime(&naive), |t| t.with_timezone(&Utc))
        })
}

struct TimeFormat {
    unix: bool,
    tz: Tz,
}

impl TimeFormat {
    fn hour(&self, t: DateTime<Utc>) -> Time {
        if self.unix {
            Time::Unix(t.timestamp())
        } else {
            Time::Iso(
                t.with_timezone(&self.tz)
                    .format("%Y-%m-%dT%H:%M")
                    .to_string(),
            )
        }
    }

    fn day(&self, date: NaiveDate) -> Time {
        if self.unix {
            Time::Unix(local_midnight(self.tz, date).timestamp())
        } else {
            Time::Iso(date.format("%Y-%m-%d").to_string())
        }
    }

    fn unit(&self) -> &'static str {
        if self.unix { "unixtime" } else { "iso8601" }
    }
}

// Only overlay measurements whose meaning and units match the existing current API.
// Unknown/missing/sentinel values are not allowed to erase the original forecast.
fn enrich_current(point: &mut HourlyPoint, analysis: &CurrentAnalysis) {
    fn valid(value: &Option<Scalar>, low: f64, high: f64) -> Option<f32> {
        value
            .as_ref()?
            .number()
            .filter(|v| (low..=high).contains(v))
            .map(|v| v as f32)
    }
    if let Some(v) = valid(&analysis.temperature, -90.0, 65.0) {
        point.temperature = v;
    }
    if let Some(v) = valid(&analysis.relative_humidity, 0.0, 100.0) {
        point.relative_humidity = v;
    }
    if let Some(v) = valid(&analysis.dew_point_temp, -90.0, 65.0) {
        point.dew_point = v;
    }
    if let Some(v) = valid(&analysis.feels_like, -90.0, 80.0) {
        point.feels_like = v;
    }
    if let Some(v) = valid(&analysis.wind_speed, 0.0, 250.0) {
        point.wind_speed = v;
    }
    if let Some(v) = valid(&analysis.gust_speed, 0.0, 250.0) {
        point.wind_gust = Some(v);
    }
    if let Some(v) = valid(&analysis.u_v_index, 0.0, 25.0) {
        point.uv_index = Some(v);
    }
}

#[utoipa::path(get, path = "/v1/forecast", tag = "open-meteo", params(Params),
    responses((status = 200, body = om::Forecast), (status = 400, description = "Bad parameter", body = weather_api::ApiError), (status = 503, description = "No forecast loaded yet", body = weather_api::ApiError)))]
pub async fn forecast(
    State(state): State<AppState>,
    Query(params): Query<Params>,
) -> Result<Json<om::Forecast>, ApiError> {
    let started = std::time::Instant::now();
    let (Some(lat), Some(lon)) = (params.latitude, params.longitude) else {
        return Err(ApiError::bad_request(
            "Parameter 'latitude' and 'longitude' are required",
        ));
    };
    let units = Units::parse(&params)?;
    let hourly_vars = parse_vars(&params.hourly, HourlyVar::parse)?;
    let current_vars = parse_vars(&params.current, HourlyVar::parse)?;
    let daily_vars = parse_vars(&params.daily, DailyVar::parse)?;
    let (tz, tz_name) = parse_timezone(params.timezone.as_deref())?;
    let fmt = TimeFormat {
        unix: match params.timeformat.as_deref().unwrap_or("iso8601") {
            "iso8601" => false,
            "unixtime" => true,
            other => return Err(ApiError::bad_request(format!("Invalid timeformat {other}"))),
        },
        tz,
    };
    let forecast_days = params.forecast_days.unwrap_or(7);
    let past_days = params.past_days.unwrap_or(0);
    if forecast_days > MAX_FORECAST_DAYS || past_days > MAX_PAST_DAYS {
        return Err(ApiError::bad_request(format!(
            "forecast_days must be 0-{MAX_FORECAST_DAYS} and past_days 0-{MAX_PAST_DAYS}"
        )));
    }

    let snap = state.require_snapshot()?;
    let resolved = resolve(&snap, LocationQuery::Coords(lat, lon))?;
    let meta = &resolved.location.location_meta_data;
    let (loc_lat, loc_lon) = (meta.display_lat as f64, meta.display_lon as f64);
    let by_time: HashMap<i64, &HourlyPoint> = resolved
        .hourly
        .iter()
        .map(|p| (p.time_utc().timestamp(), p))
        .collect();

    let now = state.now();
    let now_local = now.with_timezone(&tz);
    let first_day = now_local.date_naive() - Duration::days(past_days as i64);
    let days: Vec<NaiveDate> = first_day
        .iter_days()
        .take((past_days + forecast_days) as usize)
        .collect();

    let units_map = |pairs: Vec<(&str, &str)>| -> om::Units {
        pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let mut body = om::Forecast {
        latitude: round(loc_lat, 4),
        longitude: round(loc_lon, 4),
        generationtime_ms: 0.0,
        utc_offset_seconds: now_local.offset().fix().local_minus_utc(),
        timezone: tz_name,
        timezone_abbreviation: now_local.format("%Z").to_string(),
        elevation: meta.display_height as f64,
        current_units: None,
        current: None,
        current_weather_units: None,
        current_weather: None,
        hourly_units: None,
        hourly: None,
        daily_units: None,
        daily: None,
    };

    if params.current_weather == Some(true) || !current_vars.is_empty() {
        let hour_start = now.timestamp() - now.timestamp().rem_euclid(3600);
        let mut point = by_time.get(&hour_start).copied().cloned();
        if let Some(point) = point.as_mut()
            && let Some(analysis) = state.website.current_for(meta.location_id, now).await
        {
            enrich_current(point, &analysis);
        }
        let hour = DateTime::from_timestamp(hour_start, 0).ok_or_else(|| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the current time is out of range",
            )
        })?;
        let value = |v: HourlyVar| {
            point
                .as_ref()
                .and_then(|p| num(v.value(p, &units, loc_lat, loc_lon)))
        };

        if !current_vars.is_empty() {
            let mut cur_units = units_map(vec![("time", fmt.unit()), ("interval", "seconds")]);
            for (name, var) in &current_vars {
                cur_units.insert((*name).into(), var.unit(&units).into());
            }
            body.current_units = Some(cur_units);
            body.current = Some(Current {
                time: fmt.hour(hour),
                interval: 3600,
                values: current_vars
                    .iter()
                    .map(|(name, var)| ((*name).to_string(), value(*var)))
                    .collect(),
            });
        }
        if params.current_weather == Some(true) {
            body.current_weather_units = Some(units_map(vec![
                ("time", fmt.unit()),
                ("interval", "seconds"),
                ("temperature", units.temp_unit()),
                ("windspeed", units.wind_unit()),
                ("winddirection", "°"),
                ("is_day", ""),
                ("weathercode", "wmo code"),
            ]));
            body.current_weather = Some(CurrentWeather {
                time: fmt.hour(hour),
                interval: 3600,
                temperature: value(HourlyVar::Temperature),
                windspeed: value(HourlyVar::WindSpeed),
                winddirection: value(HourlyVar::WindDirection),
                is_day: value(HourlyVar::IsDay),
                weathercode: value(HourlyVar::WeatherCode),
            });
        }
    }

    if !hourly_vars.is_empty() {
        let start = days.first().map_or(now, |d| local_midnight(tz, *d));
        let end = days
            .last()
            .map_or(now, |d| local_midnight(tz, *d + Duration::days(1)));
        let hours: Vec<DateTime<Utc>> = (0..)
            .map(|h| start + Duration::hours(h))
            .take_while(|t| *t < end)
            .collect();

        let mut h_units = units_map(vec![("time", fmt.unit())]);
        for (name, var) in &hourly_vars {
            h_units.insert((*name).into(), var.unit(&units).into());
        }
        body.hourly_units = Some(h_units);
        body.hourly = Some(Series {
            time: hours.iter().map(|t| fmt.hour(*t)).collect(),
            values: hourly_vars
                .iter()
                .map(|(name, var)| {
                    let values = hours
                        .iter()
                        .map(|t| {
                            by_time
                                .get(&t.timestamp())
                                .and_then(|p| num(var.value(p, &units, loc_lat, loc_lon)))
                        })
                        .collect();
                    ((*name).to_string(), values)
                })
                .collect(),
        });
    }

    if !daily_vars.is_empty() {
        let buckets: Vec<Vec<&HourlyPoint>> = days
            .iter()
            .map(|d| {
                let (from, to) = (
                    local_midnight(tz, *d),
                    local_midnight(tz, *d + Duration::days(1)),
                );
                resolved
                    .hourly
                    .iter()
                    .filter(|p| (from..to).contains(&p.time_utc()))
                    .collect()
            })
            .collect();

        // IMS daily summaries are for Israel calendar days.
        let israel_days = matches!(tz.name(), "Asia/Jerusalem" | "Asia/Tel_Aviv" | "Israel");
        let ims_daily = |d: &NaiveDate| {
            israel_days
                .then(|| resolved.daily.iter().find(|s| s.date == *d))
                .flatten()
        };
        let mut d_units = units_map(vec![("time", fmt.unit())]);
        for (name, var) in &daily_vars {
            d_units.insert((*name).into(), var.unit(&units).into());
        }
        body.daily_units = Some(d_units);
        body.daily = Some(Series {
            time: days.iter().map(|d| fmt.day(*d)).collect(),
            values: daily_vars
                .iter()
                .map(|(name, var)| {
                    let values = buckets
                        .iter()
                        .zip(&days)
                        .map(|(b, d)| num(var.value(b, ims_daily(d), &units)))
                        .collect();
                    ((*name).to_string(), values)
                })
                .collect(),
        });
    }

    body.generationtime_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(Json(body))
}

/// A computed value as a JSON number; `null` (or anything else) becomes `None`.
fn num(v: Value) -> Option<Number> {
    match v {
        Value::Number(n) => Some(n),
        Value::Null | Value::Bool(_) | Value::String(_) | Value::Array(_) | Value::Object(_) => {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::server::test_support::*;
    use axum::http::StatusCode;
    use serde_json::Value;

    const TLV: &str = "latitude=32.08&longitude=34.78";

    fn index_of(json: &Value, time: &str) -> usize {
        json["hourly"]["time"]
            .as_array()
            .unwrap()
            .iter()
            .position(|t| t == time)
            .unwrap_or_else(|| panic!("{time} not in response"))
    }

    #[tokio::test]
    async fn hourly_gmt_defaults() {
        let (status, json) = get_json(
            state_at(NOW),
            &format!("/v1/forecast?{TLV}&hourly=temperature_2m,precipitation,weather_code"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["timezone"], "GMT");
        assert_eq!(json["utc_offset_seconds"], 0);
        assert_eq!(json["latitude"], 32.0821);
        assert_eq!(json["hourly_units"]["temperature_2m"], "°C");
        assert_eq!(json["hourly_units"]["weather_code"], "wmo code");
        let time = json["hourly"]["time"].as_array().unwrap();
        assert_eq!(time.len(), 7 * 24);
        assert_eq!(time[0], "2026-09-30T00:00");
        let temps = json["hourly"]["temperature_2m"].as_array().unwrap();
        assert_eq!(temps.len(), time.len());
        assert!(temps[0].is_number());
    }

    #[tokio::test]
    async fn hourly_uses_real_ims_hours() {
        let (_, json) = get_json(
            state_at(NOW),
            &format!(
                "/v1/forecast?{TLV}&timezone=auto&forecast_days=3\
                 &hourly=precipitation,precipitation_probability,wind_gusts_10m"
            ),
        )
        .await;
        assert_eq!(json["timezone"], "Asia/Jerusalem");
        assert_eq!(json["timezone_abbreviation"], "IDT");
        assert_eq!(json["utc_offset_seconds"], 10800);
        assert_eq!(json["hourly_units"]["precipitation_probability"], "%");
        assert_eq!(json["hourly_units"]["wind_gusts_10m"], "km/h");
        // Rain between two XML samples, only visible in the IMS hourly data.
        let i = index_of(&json, "2026-10-02T11:00");
        assert_eq!(json["hourly"]["precipitation"][i], 0.77);
        assert_eq!(json["hourly"]["precipitation_probability"][i], 10);
        assert_eq!(json["hourly"]["wind_gusts_10m"][i], 37.0);
    }

    #[tokio::test]
    async fn xml_fallback_interpolates_and_nulls_json_only_fields() {
        let (_, json) = get_json(
            xml_state_at(NOW),
            &format!(
                "/v1/forecast?{TLV}&timezone=auto&forecast_days=3\
                 &hourly=temperature_2m,precipitation,precipitation_probability"
            ),
        )
        .await;
        let i = index_of(&json, "2026-10-02T11:00");
        // The XML samples at 09:00 and 15:00 are dry, so the rain at 11:00 is missed.
        assert_eq!(json["hourly"]["precipitation"][i], 0.0);
        assert!(json["hourly"]["precipitation_probability"][i].is_null());
        assert!(json["hourly"]["temperature_2m"][i].is_number());
    }

    #[tokio::test]
    async fn missing_hours_are_null() {
        let (_, json) = get_json(
            state_at(NOW),
            &format!("/v1/forecast?{TLV}&hourly=temperature_2m&forecast_days=16"),
        )
        .await;
        let temps = json["hourly"]["temperature_2m"].as_array().unwrap();
        assert_eq!(temps.len(), 16 * 24);
        assert!(temps.last().unwrap().is_null());
    }

    #[tokio::test]
    async fn ims_weather_code_extension() {
        let (status, json) = get_json(
            state_at(NOW),
            &format!(
                "/v1/forecast?{TLV}&timezone=Asia/Jerusalem&hourly=weather_code,ims_weather_code\
                 &daily=weather_code,ims_weather_code"
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["hourly_units"]["ims_weather_code"], "ims code");
        let (wmo, ims) = (
            &json["hourly"]["weather_code"],
            &json["hourly"]["ims_weather_code"],
        );
        let i = index_of(&json, "2026-09-30T22:00");
        let code = ims[i].as_i64().unwrap() as i32;
        assert!(code >= 1000, "{code}");
        assert_eq!(wmo[i], super::wmo_code(code));
        // Israel days use IMS's own daily summary code.
        assert!(json["daily"]["ims_weather_code"][1].as_i64().unwrap() >= 1000);
    }

    #[tokio::test]
    async fn daily_and_current() {
        let (status, json) = get_json(
            state_at(NOW),
            &format!(
                "/v1/forecast?{TLV}&timezone=Asia/Jerusalem&current=temperature_2m,is_day\
                 &current_weather=true\
                 &daily=temperature_2m_max,temperature_2m_min,precipitation_sum,weather_code,\
                 uv_index_max,wind_direction_10m_dominant,precipitation_probability_max,wind_gusts_10m_max"
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["current"]["time"], "2026-09-30T21:00");
        assert_eq!(json["current"]["interval"], 3600);
        assert!(json["current"]["temperature_2m"].is_number());
        assert_eq!(json["current"]["is_day"], 0);
        assert!(json["current_weather"]["weathercode"].is_number());
        let daily = &json["daily"];
        assert_eq!(daily["time"][0], "2026-09-30");
        assert_eq!(daily["time"].as_array().unwrap().len(), 7);
        // IMS's own daily summary for Tel Aviv Coast on Oct 1: 22-28 °C, max UV 7.
        assert_eq!(daily["temperature_2m_max"][1], 28.0);
        assert_eq!(daily["temperature_2m_min"][1], 22.0);
        assert_eq!(daily["uv_index_max"][1], 7.0);
        assert!(daily["precipitation_probability_max"][2].as_i64().unwrap() >= 10);
        assert!(daily["wind_gusts_10m_max"][2].as_f64().unwrap() >= 37.0);
    }

    #[tokio::test]
    async fn daily_in_gmt_uses_hourly_values_not_israel_days() {
        let (_, json) = get_json(
            state_at(NOW),
            &format!("/v1/forecast?{TLV}&daily=temperature_2m_max"),
        )
        .await;
        assert!(json["daily"]["temperature_2m_max"][1].is_number());
    }

    #[tokio::test]
    async fn unit_conversions() {
        let base = format!("/v1/forecast?{TLV}&current=temperature_2m,wind_speed_10m");
        let (_, c) = get_json(state_at(NOW), &base).await;
        let (_, f) = get_json(
            state_at(NOW),
            &format!("{base}&temperature_unit=fahrenheit&wind_speed_unit=ms"),
        )
        .await;
        let tc = c["current"]["temperature_2m"].as_f64().unwrap();
        let tf = f["current"]["temperature_2m"].as_f64().unwrap();
        assert!((tf - (tc * 9.0 / 5.0 + 32.0)).abs() < 0.2);
        let kmh = c["current"]["wind_speed_10m"].as_f64().unwrap();
        let ms = f["current"]["wind_speed_10m"].as_f64().unwrap();
        assert!((ms - kmh / 3.6).abs() < 0.1);
        assert_eq!(f["current_units"]["temperature_2m"], "°F");
        assert_eq!(f["current_units"]["wind_speed_10m"], "m/s");
    }

    #[tokio::test]
    async fn unixtime_format() {
        let (_, json) = get_json(
            state_at(NOW),
            &format!(
                "/v1/forecast?{TLV}&hourly=temperature_2m&timeformat=unixtime&forecast_days=1"
            ),
        )
        .await;
        assert_eq!(json["hourly_units"]["time"], "unixtime");
        // 2026-09-30T00:00:00Z
        assert_eq!(json["hourly"]["time"][0], 1790726400);
    }

    #[tokio::test]
    async fn errors() {
        for (uri, needle) in [
            ("/v1/forecast?hourly=temperature_2m", "latitude"),
            (
                &format!("/v1/forecast?{TLV}&hourly=cape") as &str,
                "invalid String value cape",
            ),
            (
                &format!("/v1/forecast?{TLV}&timezone=Mars/Base"),
                "Invalid timezone",
            ),
            (
                &format!("/v1/forecast?{TLV}&forecast_days=40"),
                "forecast_days",
            ),
            (
                "/v1/forecast?latitude=51.5&longitude=-0.12",
                "no IMS forecast location",
            ),
        ] {
            let (status, json) = get_json(state_at(NOW), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(json["error"], true);
            assert!(
                json["reason"].as_str().unwrap().contains(needle),
                "{uri}: {json}"
            );
        }
    }
}
