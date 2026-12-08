//! Rain alerts: POST an ntfy-style message (plain-text body, `Title`/`Tags`/`Priority`
//! headers) to a URL some minutes before rain is forecast at one location. ntfy.sh reads it
//! as a notification; any other webhook gets the same body and headers.

use chrono::{DateTime, Duration, Utc};
use tracing::{info, warn};

use super::{AppState, LocationQuery, resolve};
use crate::hourly::HourlyPoint;

pub struct NotifyOptions {
    /// e.g. `https://ntfy.sh/my-rain-topic`
    pub url: String,
    pub location: String,
    /// Send this long before the first rainy hour starts.
    pub lead: Duration,
}

/// A run of consecutive rainy hours.
#[derive(Debug, PartialEq)]
pub struct RainSpell<'a> {
    pub hours: &'a [HourlyPoint],
}

impl RainSpell<'_> {
    fn start(&self) -> DateTime<Utc> {
        self.hours[0].time_utc()
    }
    fn end(&self) -> DateTime<Utc> {
        self.hours[self.hours.len() - 1].time_utc() + Duration::hours(1)
    }
}

/// The rain spell to alert about now: the first one whose start is within `lead` of `now`,
/// that hasn't ended, and that starts after `notified_until` (the end of the last alerted spell).
pub fn due_spell(
    hourly: &[HourlyPoint],
    now: DateTime<Utc>,
    lead: Duration,
    notified_until: Option<DateTime<Utc>>,
) -> Option<RainSpell<'_>> {
    let wet = |h: &HourlyPoint| h.precipitation > 0.0;
    let first = hourly.iter().position(|h| {
        wet(h)
            && h.time_utc() + Duration::hours(1) > now
            && notified_until.is_none_or(|t| h.time_utc() >= t)
    })?;
    if hourly[first].time_utc() - lead > now {
        return None;
    }
    let len = hourly[first..].iter().take_while(|h| wet(h)).count();
    Some(RainSpell {
        hours: &hourly[first..first + len],
    })
}

fn message(location: &str, spell: &RainSpell) -> (String, String) {
    let fmt = |t: DateTime<Utc>| t.with_timezone(&chrono_tz::Asia::Jerusalem).format("%H:%M");
    let total: f32 = spell.hours.iter().map(|h| h.precipitation).sum();
    let title = format!(
        "Rain in {location} {}-{} ({total:.1} mm)",
        fmt(spell.start()),
        fmt(spell.end())
    );
    let body = spell
        .hours
        .iter()
        .map(|h| {
            let chance = h
                .precipitation_probability
                .map(|p| format!(", {p:.0}% chance"))
                .unwrap_or_default();
            format!(
                "{} 🌧️ {:.1} mm{chance}, {:.0}°C",
                fmt(h.time_utc()),
                h.precipitation,
                h.temperature
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    (title, body)
}

fn send(url: &str, title: &str, body: String) -> Result<(), crate::Error> {
    crate::http::builder()
        .build()?
        .post(url)
        .header("Title", title)
        .header("Tags", "cloud_with_rain")
        .header("Priority", "high")
        .body(body)
        .send()?
        .error_for_status()?;
    Ok(())
}

/// Check the latest forecast once a minute; alert once per rain spell.
pub async fn run(state: AppState, opts: NotifyOptions) {
    let mut notified_until = None;
    loop {
        if let Some(snap) = state.snapshot() {
            let alert = match resolve(&snap, LocationQuery::Name(&opts.location)) {
                Ok(r) => due_spell(r.hourly, state.now(), opts.lead, notified_until).map(|s| {
                    let name = r.location.location_meta_data.location_name_eng.trim();
                    (message(name, &s), s.end())
                }),
                Err(e) => {
                    warn!("rain alert location: {}", e.reason);
                    None
                }
            };
            if let Some(((title, body), end)) = alert {
                let url = opts.url.clone();
                let t = title.clone();
                match tokio::task::spawn_blocking(move || send(&url, &t, body)).await {
                    Ok(Ok(())) => {
                        info!(%title, "rain alert sent");
                        notified_until = Some(end);
                    }
                    // Not marked as sent: retried next minute.
                    Ok(Err(e)) => warn!("rain alert failed: {e}"),
                    Err(e) => warn!("rain alert task failed: {e}"),
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    #[test]
    fn alerts_once_per_spell_within_lead() {
        let state = state_at(NOW);
        let snap = state.snapshot().unwrap();
        let hourly = resolve(&snap, LocationQuery::Name("Tel Aviv Coast"))
            .unwrap()
            .hourly
            .to_vec();
        // Make 03:00-05:00 UTC rainy and everything else dry, so the test owns the data.
        let mut hourly: Vec<_> = hourly
            .into_iter()
            .map(|mut h| {
                h.precipitation = 0.0;
                h
            })
            .collect();
        let start = at("2026-10-01T03:00:00Z");
        for h in hourly.iter_mut() {
            if h.time_utc() >= start && h.time_utc() < start + Duration::hours(2) {
                h.precipitation = 1.5;
            }
        }
        let lead = Duration::minutes(30);
        assert_eq!(
            due_spell(&hourly, at("2026-10-01T02:29:00Z"), lead, None),
            None
        );
        let spell = due_spell(&hourly, at("2026-10-01T02:30:00Z"), lead, None).unwrap();
        assert_eq!(
            (spell.start(), spell.end()),
            (start, start + Duration::hours(2))
        );
        // Hourly refresh missed the lead window: still alert while it's raining.
        assert!(due_spell(&hourly, at("2026-10-01T04:10:00Z"), lead, None).is_some());
        // Already alerted.
        let until = Some(spell.end());
        assert_eq!(
            due_spell(&hourly, at("2026-10-01T03:10:00Z"), lead, until),
            None
        );

        let (title, body) = message("Tel Aviv Coast", &spell);
        assert_eq!(title, "Rain in Tel Aviv Coast 06:00-08:00 (3.0 mm)");
        assert_eq!(body.lines().count(), 2);
        assert!(body.starts_with("06:00 🌧️ 1.5 mm"), "{body}");
    }
}
