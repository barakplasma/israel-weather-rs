//! The forecast as the UI uses it: hourly rows and days, built from an Open-Meteo response
//! requested in Israel local time.

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Timelike, Weekday};
use weather_api::openmeteo::{DailyVar, Forecast, ForecastQuery, HourlyVar, Time};

const HOURLY: [HourlyVar; 11] = [
    HourlyVar::Temperature,
    HourlyVar::ApparentTemperature,
    HourlyVar::Precipitation,
    HourlyVar::PrecipitationProbability,
    HourlyVar::WeatherCode,
    HourlyVar::WindSpeed,
    HourlyVar::WindGusts,
    HourlyVar::RelativeHumidity,
    HourlyVar::UvIndex,
    HourlyVar::IsDay,
    HourlyVar::ImsWeatherCode,
];
const DAILY: [DailyVar; 6] = [
    DailyVar::TemperatureMax,
    DailyVar::TemperatureMin,
    DailyVar::WeatherCode,
    DailyVar::PrecipitationSum,
    DailyVar::PrecipitationProbabilityMax,
    DailyVar::ImsWeatherCode,
];

pub fn query(latitude: f64, longitude: f64) -> ForecastQuery {
    ForecastQuery {
        latitude,
        longitude,
        hourly: HOURLY.to_vec(),
        daily: DAILY.to_vec(),
        timezone: Some("Asia/Jerusalem".into()),
        forecast_days: Some(7),
        ..Default::default()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hour {
    /// Israel local time.
    pub time: NaiveDateTime,
    pub temperature: f64,
    pub feels_like: f64,
    /// mm in this hour.
    pub precipitation: f64,
    /// %; only where IMS published hourly data.
    pub chance: Option<f64>,
    /// WMO code.
    pub code: u8,
    /// IMS code: finer than WMO ("hot", "dust", "windy").
    pub ims: Option<i32>,
    pub wind: f64,
    pub gust: Option<f64>,
    pub humidity: f64,
    pub uv: Option<f64>,
    pub is_day: bool,
}

impl Hour {
    /// Rain is measurable or likely.
    pub fn rain_likely(&self) -> bool {
        self.precipitation > 0.0 || self.chance.unwrap_or(0.0) >= 40.0
    }

    /// IMS forecasts rain for this hour (e.g. "possible rain"): what the strips colour as wet.
    pub fn rain_possible(&self) -> bool {
        crate::icons::Sky::of(self.code, self.precipitation).is_wet()
    }
}

/// "Rain likely tomorrow morning", "Chance of light rain this afternoon", ... for the next 48 h,
/// using the same notion of rain as the strips so the two never disagree.
pub fn rain_summary(hours: &[Hour], now: NaiveDateTime) -> String {
    let next48 = &hours[..hours.len().min(48)];
    let first = hours.first().map(|h| h.time);
    if let Some(h) = next48.iter().find(|h| h.rain_likely()) {
        return if Some(h.time) == first {
            "Rain now".into()
        } else {
            format!("Rain likely {}", when(h.time, now))
        };
    }
    match next48.iter().find(|h| h.rain_possible()) {
        Some(h) if Some(h.time) == first => "Light rain possible now".into(),
        Some(h) => format!("Chance of light rain {}", when(h.time, now)),
        None => "No rain in the next two days".into(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Day {
    pub date: NaiveDate,
    pub min: f64,
    pub max: f64,
    pub code: u8,
    pub ims: Option<i32>,
    /// Forecast precipitation total in mm; None when the API has no value.
    pub rain: Option<f64>,
    pub chance: f64,
    pub hours: Vec<Hour>,
}

impl Day {
    pub fn wet(&self) -> bool {
        self.chance > 0.0
            || self.rain.is_some_and(|r| r > 0.0)
            || self.hours.iter().any(|h| h.rain_possible())
    }

    /// Show the amount on every rain-possible day, including an explicit zero.
    pub fn rain_amount_label(&self) -> Option<String> {
        self.wet().then(|| match self.rain {
            None => "– mm".into(),
            Some(r) if r > 0.0 && r < 0.1 => "<0.1 mm".into(),
            Some(r) => format!("{r:.1} mm"),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    /// From the current hour on.
    pub hours: Vec<Hour>,
    pub days: Vec<Day>,
    pub now: NaiveDateTime,
}

fn local(t: &Time, utc_offset: i32) -> Option<NaiveDateTime> {
    match t {
        Time::Iso(s) => NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M")
            .or_else(|_| {
                NaiveDate::parse_from_str(s, "%Y-%m-%d").map(|d| d.and_hms_opt(0, 0, 0).unwrap())
            })
            .ok(),
        Time::Unix(secs) => {
            DateTime::from_timestamp(secs + utc_offset as i64, 0).map(|t| t.naive_utc())
        }
    }
}

impl Model {
    /// `now_ms` is the browser's clock (ms since the epoch).
    pub fn new(f: &Forecast, now_ms: f64) -> Self {
        let now =
            DateTime::from_timestamp_millis(now_ms as i64 + f.utc_offset_seconds as i64 * 1000)
                .map(|t| t.naive_utc())
                .unwrap_or_default();
        let hour_start = now.date().and_hms_opt(now.hour(), 0, 0).unwrap_or(now);
        let mut all = vec![];
        if let Some(h) = &f.hourly {
            let col = |v: HourlyVar| h.f64s(v.name());
            let [
                temp,
                feels,
                precip,
                chance,
                code,
                wind,
                gust,
                hum,
                uv,
                day,
                ims,
            ] = HOURLY.map(col);
            for (i, t) in h.time.iter().enumerate() {
                let (Some(time), Some(Some(temperature))) =
                    (local(t, f.utc_offset_seconds), temp.get(i))
                else {
                    continue; // hours IMS has no forecast for are null
                };
                let at = |c: &[Option<f64>]| c.get(i).copied().flatten();
                all.push(Hour {
                    time,
                    temperature: *temperature,
                    feels_like: at(&feels).unwrap_or(*temperature),
                    precipitation: at(&precip).unwrap_or(0.0),
                    chance: at(&chance),
                    code: at(&code).unwrap_or(3.0) as u8,
                    ims: at(&ims).map(|c| c as i32),
                    wind: at(&wind).unwrap_or(0.0),
                    gust: at(&gust),
                    humidity: at(&hum).unwrap_or(0.0),
                    uv: at(&uv),
                    is_day: at(&day).unwrap_or(1.0) > 0.0,
                });
            }
        }
        let mut days = vec![];
        if let Some(d) = &f.daily {
            let [max, min, code, rain, chance, ims] = DAILY.map(|v| d.f64s(v.name()));
            for (i, t) in d.time.iter().enumerate() {
                let Some(date) = local(t, f.utc_offset_seconds).map(|t| t.date()) else {
                    continue;
                };
                let hours: Vec<Hour> = all
                    .iter()
                    .filter(|h| h.time.date() == date)
                    .cloned()
                    .collect();
                let (Some(Some(mx)), Some(Some(mn))) = (max.get(i), min.get(i)) else {
                    continue;
                };
                if hours.is_empty() {
                    continue;
                }
                let at = |c: &[Option<f64>]| c.get(i).copied().flatten();
                days.push(Day {
                    date,
                    min: *mn,
                    max: *mx,
                    code: at(&code).unwrap_or(3.0) as u8,
                    ims: at(&ims).map(|c| c as i32),
                    rain: at(&rain),
                    chance: at(&chance).unwrap_or(if at(&rain).unwrap_or(0.0) > 0.0 {
                        100.0
                    } else {
                        0.0
                    }),
                    hours,
                });
            }
        }
        Self {
            hours: all.into_iter().filter(|h| h.time >= hour_start).collect(),
            days: days.into_iter().filter(|d| d.date >= now.date()).collect(),
            now,
        }
    }
}

pub fn weekday(d: NaiveDate) -> &'static str {
    match d.weekday() {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

/// "this evening", "tomorrow morning", "Tuesday afternoon".
pub fn when(t: NaiveDateTime, now: NaiveDateTime) -> String {
    let h = t.hour();
    let part = match h {
        0..5 => "night",
        5..12 => "morning",
        12..17 => "afternoon",
        17..21 => "evening",
        _ => "night",
    };
    let days = (t.date() - now.date()).num_days();
    match days {
        0 if part == "night" => "tonight".into(),
        0 => format!("this {part}"),
        1 => format!("tomorrow {part}"),
        _ => format!("{} {part}", weekday(t.date())),
    }
}

pub fn hh(t: NaiveDateTime) -> String {
    t.format("%H:%M").to_string()
}

/// CSS gradient for a day's temperature bar, which spans `min..max`. Colour follows the
/// temperature itself (cool at 5°, warm at 35°, so a given temperature looks the same on
/// every day); opacity follows how many of the day's hours fall in that degree.
pub fn temp_gradient(hours: &[Hour], min: f64, max: f64) -> String {
    let degree = |t: f64| t.floor() as i32;
    let (first, last) = (degree(min), degree(max).max(degree(min)));
    let mut counts = vec![0usize; (last - first + 1) as usize];
    for h in hours {
        counts[(degree(h.temperature).clamp(first, last) - first) as usize] += 1;
    }
    let peak = counts.iter().copied().max().unwrap_or(0).max(1) as f64;
    let span = max - min;
    let mut stops: Vec<String> = counts
        .iter()
        .enumerate()
        .map(|(i, &n)| {
            let t = (first + i as i32) as f64 + 0.5;
            let at = if span > 0.0 { ((t - min) / span * 100.0).clamp(0.0, 100.0) } else { 50.0 };
            let warm = ((t - 5.0) / 30.0).clamp(0.0, 1.0) * 100.0;
            // Floor the opacity so degrees with no hours still read as part of the range.
            let alpha = 25.0 + 75.0 * n as f64 / peak;
            format!(
                "color-mix(in srgb, color-mix(in oklab, var(--warm) {warm:.0}%, var(--cool)) {alpha:.0}%, transparent) {at:.0}%"
            )
        })
        .collect();
    if stops.len() == 1 {
        stops.push(stops[0].clone()); // a gradient needs two stops
    }
    format!("linear-gradient(90deg, {})", stops.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forecast() -> Forecast {
        serde_json::from_str(
            r#"{"latitude":32,"longitude":34.8,"generationtime_ms":0,"utc_offset_seconds":7200,
            "timezone":"Asia/Jerusalem","timezone_abbreviation":"IST","elevation":10,
            "hourly":{"time":["2026-10-28T20:00","2026-10-28T21:00","2026-10-28T22:00","2026-10-29T00:00"],
              "temperature_2m":[20,21,null,18],"apparent_temperature":[20,21,null,18],
              "precipitation":[0,0.4,null,0],"precipitation_probability":[5,60,null,null],
              "weather_code":[0,61,null,3],"ims_weather_code":[1310,1560,null,1230],"wind_speed_10m":[5,6,null,7],"wind_gusts_10m":[null,null,null,null],
              "relative_humidity_2m":[60,70,null,80],"uv_index":[0,0,null,0],"is_day":[0,0,null,0]},
            "daily":{"time":["2026-10-28","2026-10-29"],"temperature_2m_max":[28,26],
              "temperature_2m_min":[20,18],"weather_code":[61,3],"ims_weather_code":[1560,null],"precipitation_sum":[0.4,0],
              "precipitation_probability_max":[60,null]}}"#,
        )
        .unwrap()
    }

    fn at(temperature: f64) -> Hour {
        Hour {
            time: NaiveDateTime::parse_from_str("2026-10-28T21:00", "%Y-%m-%dT%H:%M").unwrap(),
            temperature,
            feels_like: temperature,
            precipitation: 0.0,
            chance: None,
            code: 0,
            ims: None,
            wind: 0.0,
            gust: None,
            humidity: 50.0,
            uv: None,
            is_day: false,
        }
    }

    #[test]
    fn temp_gradient_is_opaque_where_the_day_spends_its_time() {
        // Three hours at 15°, one at 17.8°: 15..=17 are three degrees.
        let hours: Vec<Hour> = [15.2, 15.6, 15.9, 17.8].into_iter().map(at).collect();
        let g = temp_gradient(&hours, 15.0, 17.8);
        assert_eq!(g.matches("transparent").count(), 3);
        // Most-visited degree is fully opaque; the empty one keeps the 25% floor.
        assert!(g.contains(" 100%, transparent) "));
        assert!(g.contains(" 25%, transparent) "));
        // Colour comes from the temperature, not the day: 15° is cooler than 17°.
        assert!(g.contains("var(--warm) 35%"));
        assert!(g.contains("var(--warm) 42%"));
    }

    #[test]
    fn temp_gradient_for_a_flat_day_has_two_stops() {
        let g = temp_gradient(&[at(20.0), at(20.4)], 20.0, 20.4);
        assert_eq!(g.matches("color-mix(in srgb").count(), 2);
    }

    #[test]
    fn drops_past_and_missing_hours() {
        // 2026-10-28T19:10Z = 21:10 Israel (UTC+2).
        let now = DateTime::parse_from_rfc3339("2026-10-28T19:10:00.358Z").unwrap();
        let m = Model::new(&forecast(), now.timestamp_millis() as f64);
        assert_eq!(hh(m.now), "21:10");
        assert_eq!(m.hours.len(), 2);
        assert_eq!(hh(m.hours[0].time), "21:00");
        assert!(m.hours[0].rain_likely());
        assert_eq!(rain_summary(&m.hours, m.now), "Rain now");
        assert_eq!(m.days.len(), 2);
        assert_eq!(
            m.days[0].hours.len(),
            2,
            "today keeps its past hours for the graph"
        );
        assert_eq!(m.days[1].chance, 0.0);
        assert_eq!(
            (m.hours[0].ims, m.days[0].ims, m.days[1].ims),
            (Some(1560), Some(1560), None)
        );
    }

    #[test]
    fn wet_days_display_zero_trace_and_missing_rain_amounts() {
        let now = DateTime::parse_from_rfc3339("2026-10-28T19:10:00Z").unwrap();
        let m = Model::new(&forecast(), now.timestamp_millis() as f64);
        assert_eq!(m.days[0].rain_amount_label().as_deref(), Some("0.4 mm"));
        assert_eq!(m.days[1].rain, Some(0.0));
        assert_eq!(m.days[1].rain_amount_label(), None);

        // A positive chance with a forecast of zero accumulation must not hide the amount.
        let mut day = m.days[1].clone();
        day.chance = 15.0;
        assert_eq!(day.rain_amount_label().as_deref(), Some("0.0 mm"));
        day.rain = Some(0.04);
        assert_eq!(day.rain_amount_label().as_deref(), Some("<0.1 mm"));
        day.rain = None;
        assert_eq!(day.rain_amount_label().as_deref(), Some("– mm"));
    }

    #[test]
    fn summary_matches_strip_for_possible_rain() {
        let t = |s| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M").unwrap();
        let hour = |time, code, mm, chance| Hour {
            time: t(time),
            temperature: 20.0,
            feels_like: 20.0,
            precipitation: mm,
            chance,
            code,
            ims: None,
            wind: 0.0,
            gust: None,
            humidity: 50.0,
            uv: None,
            is_day: true,
        };
        let now = t("2026-10-30T11:40");
        // The 2026-10-30 Givatayim case: IMS "light rain" at 13:00 with 0 mm and 0% chance.
        let hours = vec![
            hour("2026-10-30T11:00", 3, 0.0, Some(0.0)),
            hour("2026-10-30T13:00", 61, 0.0, Some(0.0)),
        ];
        assert_eq!(
            rain_summary(&hours, now),
            "Chance of light rain this afternoon"
        );
        let dry = vec![hour("2026-10-30T11:00", 3, 0.0, Some(10.0))];
        assert_eq!(rain_summary(&dry, now), "No rain in the next two days");
        let wet = vec![dry[0].clone(), hour("2026-10-31T07:00", 3, 0.2, None)];
        assert_eq!(rain_summary(&wet, now), "Rain likely tomorrow morning");
    }

    #[test]
    fn when_names_day_parts() {
        let t = |s| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M").unwrap();
        let now = t("2026-10-28T10:00");
        assert_eq!(when(t("2026-10-28T19:00"), now), "this evening");
        assert_eq!(when(t("2026-10-28T23:00"), now), "tonight");
        assert_eq!(when(t("2026-10-29T07:00"), now), "tomorrow morning");
        assert_eq!(when(t("2026-10-31T13:00"), now), "Saturday afternoon");
    }
}
