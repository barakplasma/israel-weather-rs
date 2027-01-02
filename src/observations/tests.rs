use super::*;
use proptest::prelude::*;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io;
use std::time::SystemTime;

use crate::services::StoredFile;

const XML: &str = r#"<RealTimeData>
  <HebrewVariablesNames><Rain>Rain</Rain></HebrewVariablesNames>
  <Observation><stn_name>TEL AVIV COAST</stn_name><stn_num>178</stn_num><time_obs>2026-11-29T17:30:00</time_obs><Rain>2.4</Rain><TD>20.1</TD><RH>84</RH><WS>2</WS></Observation>
  <Observation><stn_name>TEL AVIV COAST</stn_name><stn_num>178</stn_num><time_obs>2026-11-29T17:40:00</time_obs><Rain>1.2</Rain><TD/><RH>-999</RH><WS>3</WS></Observation>
  <Observation><stn_name>BET DAGAN</stn_name><stn_num>54</stn_num><time_obs>2026-11-29T17:40:00</time_obs><Rain>0</Rain></Observation>
  <Observation><stn_name>WRONG NAME</stn_name><stn_num>178</stn_num><time_obs>2026-11-29T17:50:00</time_obs><Rain>5</Rain></Observation>
</RealTimeData>"#;

fn catalog_json() -> Value {
    json!({"data":{"full_stations":{"auto":{
        "s-83":{"sid":"83","envista_id":"178","active":"1","name":"Tel Aviv Coast","lat":"32.058","lon":"34.7588"},
        "s-26":{"sid":"26","envista_id":"54","active":"1","name":"Bet Dagan","lat":"32.007","lon":"34.814"}
    }}}})
}

fn rows() -> Vec<StationObservation> {
    parse(XML, &catalog(&catalog_json()).unwrap()).unwrap()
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

/// An in-memory machine: files, a clock that only moves when told to, and an IMS that answers
/// with whatever `catalog` and `samples` hold (`None` is an outage).
#[derive(Default)]
struct FakeHost {
    files: RefCell<BTreeMap<PathBuf, (Vec<u8>, SystemTime)>>,
    disk_full: Cell<bool>,
    elapsed: Cell<Duration>,
    catalog: RefCell<Option<Vec<u8>>>,
    samples: RefCell<Option<Vec<u8>>>,
    requests: RefCell<Vec<String>>,
}

impl FakeHost {
    fn online() -> Self {
        let host = Self::default();
        *host.catalog.borrow_mut() = Some(catalog_json().to_string().into_bytes());
        *host.samples.borrow_mut() = Some(XML.as_bytes().to_vec());
        host
    }

    fn outage(&self) {
        *self.catalog.borrow_mut() = None;
        *self.samples.borrow_mut() = None;
    }

    fn advance(&self, by: Duration) {
        self.elapsed.set(self.elapsed.get() + by);
    }

    fn requests_for(&self, part: &str) -> usize {
        let requests = self.requests.borrow();
        requests.iter().filter(|url| url.contains(part)).count()
    }
}

impl Fs for FakeHost {
    fn read(&self, path: &Path, _limit: u64) -> io::Result<StoredFile> {
        let files = self.files.borrow();
        let (bytes, modified) = files.get(path).ok_or(io::ErrorKind::NotFound)?;
        Ok(StoredFile {
            bytes: bytes.clone(),
            modified: Some(*modified),
        })
    }

    fn replace(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        if self.disk_full.get() {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let file = (bytes.to_vec(), self.wall());
        self.files.borrow_mut().insert(path.to_owned(), file);
        Ok(())
    }
}

impl Clock for FakeHost {
    fn wall(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + self.elapsed.get()
    }

    fn monotonic(&self) -> Duration {
        self.elapsed.get()
    }
}

impl Http for FakeHost {
    fn get(&self, url: &str, _limit: u64) -> Result<Vec<u8>, Error> {
        self.requests.borrow_mut().push(url.to_owned());
        let body = if url.ends_with("climate_stations_page") {
            &self.catalog
        } else {
            &self.samples
        };
        body.borrow()
            .clone()
            .ok_or_else(|| Error::Json("IMS is down".into()))
    }
}

const CATALOG: &str = "climate_stations_page";
const SAMPLES: &str = "imslasthour.xml";

fn store(offline: bool) -> ObservationStore {
    ObservationStore::new("/cache".into(), "https://ims.example/en/", offline)
}

fn loaded(store: &ObservationStore) -> usize {
    store.rows.read().unwrap().len()
}

#[test]
fn a_second_refresh_waits_five_minutes() {
    let (host, store) = (FakeHost::online(), store(false));
    store.refresh_with(&host).unwrap();
    assert_eq!(loaded(&store), 3);
    host.advance(REFRESH_TTL - Duration::from_secs(1));
    store.refresh_with(&host).unwrap();
    assert_eq!(host.requests_for(SAMPLES), 1);
    host.advance(Duration::from_secs(1));
    store.refresh_with(&host).unwrap();
    assert_eq!(host.requests_for(SAMPLES), 2);
}

#[test]
fn a_failed_refresh_keeps_the_loaded_rows_and_also_waits() {
    let (host, store) = (FakeHost::online(), store(false));
    store.refresh_with(&host).unwrap();
    host.outage();
    host.advance(REFRESH_TTL);
    assert!(store.refresh_with(&host).is_err());
    assert_eq!(loaded(&store), 3);
    store.refresh_with(&host).unwrap();
    assert_eq!(host.requests_for(SAMPLES), 2);
}

#[test]
fn offline_reads_the_saved_rows_without_a_request() {
    let host = FakeHost::online();
    store(false).refresh_with(&host).unwrap();
    host.requests.borrow_mut().clear();
    let offline = store(true);
    offline.refresh_with(&host).unwrap();
    assert_eq!(loaded(&offline), 3);
    assert!(host.requests.borrow().is_empty());
}

#[test]
fn a_restart_during_an_outage_serves_the_saved_rows() {
    let host = FakeHost::online();
    store(false).refresh_with(&host).unwrap();
    host.outage();
    let restarted = store(false);
    assert!(restarted.refresh_with(&host).is_err());
    assert_eq!(loaded(&restarted), 3);
}

#[test]
fn the_station_catalog_is_downloaded_once_a_day() {
    let host = FakeHost::online();
    store(false).refresh_with(&host).unwrap();
    host.advance(CATALOG_TTL - Duration::from_secs(1));
    store(false).refresh_with(&host).unwrap();
    assert_eq!(host.requests_for(CATALOG), 1);
    host.advance(Duration::from_secs(1));
    store(false).refresh_with(&host).unwrap();
    assert_eq!(host.requests_for(CATALOG), 2);
}

#[test]
fn an_expired_catalog_is_used_when_ims_has_no_new_one() {
    let host = FakeHost::online();
    store(false).refresh_with(&host).unwrap();
    host.advance(CATALOG_TTL);
    *host.catalog.borrow_mut() = Some(b"<html>maintenance</html>".to_vec());
    store(false).refresh_with(&host).unwrap();
    assert_eq!(host.requests_for(CATALOG), 2);
}

#[test]
fn a_bad_response_does_not_replace_the_saved_rows() {
    let (host, store) = (FakeHost::online(), store(false));
    store.refresh_with(&host).unwrap();
    let saved = host.files.borrow().clone();
    *host.samples.borrow_mut() = Some(b"<RealTimeData/>".to_vec());
    host.advance(REFRESH_TTL);
    assert!(store.refresh_with(&host).is_err());
    assert_eq!(*host.files.borrow(), saved);
    assert_eq!(loaded(&store), 3);
}

#[test]
fn a_full_disk_does_not_hide_new_observations() {
    let (host, store) = (FakeHost::online(), store(false));
    host.disk_full.set(true);
    store.refresh_with(&host).unwrap();
    assert_eq!(loaded(&store), 3);
    assert!(host.files.borrow().is_empty());
}

#[test]
fn station_ids_are_whole_positive_numbers_that_may_be_quoted() {
    assert_eq!(station_id(&json!("178")), Some(178));
    assert_eq!(station_id(&json!(178)), Some(178));
    assert_eq!(station_id(&json!(2_147_483_647)), Some(i32::MAX));
    for bad in [
        json!(0),
        json!(-1),
        json!("1.5"),
        json!(2_147_483_648_i64),
        json!("x"),
    ] {
        assert_eq!(station_id(&bad), None, "{bad}");
    }
}

proptest! {
    #[test]
    fn ims_is_never_asked_twice_within_five_minutes(
        steps in prop::collection::vec((0_u64..900, any::<bool>()), 1..40)
    ) {
        let (host, store) = (FakeHost::online(), store(false));
        let mut last: Option<Duration> = None;
        for (wait, up) in steps {
            host.advance(Duration::from_secs(wait));
            if up {
                *host.samples.borrow_mut() = Some(XML.as_bytes().to_vec());
            } else {
                *host.samples.borrow_mut() = None;
            }
            let before = host.requests_for(SAMPLES);
            let result = store.refresh_with(&host);
            let now = host.monotonic();
            let due = last.is_none_or(|t| now - t >= REFRESH_TTL);
            prop_assert_eq!(host.requests_for(SAMPLES) - before, usize::from(due));
            prop_assert_eq!(result.is_err(), due && !up);
            if due {
                last = Some(now);
            }
        }
    }
}
