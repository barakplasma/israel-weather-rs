//! PyO3 bindings that build the `israel_weather._native` extension of the `israel-weather-rs`
//! Python package. The Python API, stubs and docs live in `python/` and docs/python-bindings.md.

use std::path::PathBuf;

use israel_weather_rs::Error;
use israel_weather_rs::client::{Client as CoreClient, ClientConfig};
use israel_weather_rs::ims_website::Endpoint;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use serde_json::Value;

pyo3::create_exception!(
    _native,
    WeatherUnavailableError,
    PyRuntimeError,
    "IMS data is missing: not cached, or the network is off or failing."
);

fn error(error: Error) -> PyErr {
    match error {
        Error::LocationNotFound { .. } => PyValueError::new_err(error.to_string()),
        _ => WeatherUnavailableError::new_err(error.to_string()),
    }
}

fn to_python(py: Python<'_>, value: Value) -> PyResult<Py<PyAny>> {
    Ok(py
        .import("json")?
        .call_method1("loads", (value.to_string(),))?
        .unbind())
}

/// Native IMS (Israel Meteorological Service) client backed by the Rust library.
///
/// Downloads the IMS XML forecast and website JSON, caches them on disk under
/// `cache_dir`, and serves later calls from that cache. With `offline=True` it
/// never touches the network. `language` is "en" or "he". `base_url` and
/// `xml_url` override the IMS endpoints (for mirrors and tests), and
/// `cache_expiration_in_sec` sets how long website JSON stays fresh.
///
/// Network I/O releases the GIL; from async code use `asyncio.to_thread`.
/// Missing data raises `WeatherUnavailableError`; bad arguments raise `ValueError`.
#[pyclass(module = "israel_weather._native")]
struct Client {
    core: CoreClient,
}

#[pymethods]
impl Client {
    #[new]
    #[pyo3(signature = (language="en", cache_dir=None, offline=false, base_url=None, xml_url=None, cache_expiration_in_sec=None))]
    fn new(
        language: &str,
        cache_dir: Option<PathBuf>,
        offline: bool,
        base_url: Option<String>,
        xml_url: Option<String>,
        cache_expiration_in_sec: Option<u64>,
    ) -> PyResult<Self> {
        if !matches!(language, "en" | "he") {
            return Err(PyValueError::new_err("language must be en or he"));
        }
        let mut config = ClientConfig {
            language: language.into(),
            offline,
            cache_expiration_in_sec,
            ..ClientConfig::default()
        };
        if let Some(path) = cache_dir {
            config.cache_dir = path;
        }
        if let Some(url) = base_url {
            config.ims_base_url = url;
        }
        if let Some(url) = xml_url {
            config.xml_url = url;
        }
        Ok(Self {
            core: CoreClient::new(config).map_err(error)?,
        })
    }

    /// Reload the XML forecast from IMS (or the cache when offline). Returns the location count.
    fn refresh(&self, py: Python<'_>) -> PyResult<usize> {
        py.detach(|| self.core.refresh()).map_err(error)
    }

    /// All XML forecast locations: id, name, latitude and longitude.
    fn locations(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let value = py.detach(|| self.core.locations()).map_err(error)?;
        to_python(py, value)
    }

    /// Normalized forecast for an IMS location id.
    ///
    /// Native hourly data overlays the XML forecast, with XML as the fallback.
    /// Returns `location`, `hourly` and `daily`; times are ISO 8601 strings.
    fn forecast(&self, py: Python<'_>, location_id: i16) -> PyResult<Py<PyAny>> {
        if location_id <= 0 {
            return Err(PyValueError::new_err("location_id must be positive"));
        }
        let value = py.detach(|| self.core.forecast(location_id)).map_err(error)?;
        to_python(py, value)
    }

    /// Raw IMS website JSON for one endpoint, with freshness metadata.
    ///
    /// `endpoint` is one of now_analysis, full_forecast_data, locations_info,
    /// warnings, warnings_metadata, weather_codes, wind_directions, regions,
    /// sea_regions or radar_satellite. now_analysis and full_forecast_data need
    /// `location_id`; the others reject it. Returns `payload` (the untouched IMS
    /// response), `fetched_at` (UTC ISO 8601) and `stale`.
    #[pyo3(signature = (endpoint, location_id=None))]
    fn website(
        &self,
        py: Python<'_>,
        endpoint: &str,
        location_id: Option<i16>,
    ) -> PyResult<Py<PyAny>> {
        let endpoint = match endpoint {
            "now_analysis" => Endpoint::Current,
            "full_forecast_data" => Endpoint::Forecast,
            "locations_info" => Endpoint::Locations,
            "warnings" => Endpoint::Warnings,
            "warnings_metadata" => Endpoint::WarningsMetadata,
            "weather_codes" => Endpoint::WeatherCodes,
            "wind_directions" => Endpoint::WindDirections,
            "regions" => Endpoint::Regions,
            "sea_regions" => Endpoint::SeaRegions,
            "radar_satellite" => Endpoint::RadarSatellite,
            _ => return Err(PyValueError::new_err("unsupported IMS endpoint")),
        };
        if matches!(endpoint, Endpoint::Current | Endpoint::Forecast) != location_id.is_some()
            || location_id.is_some_and(|id| id <= 0)
        {
            return Err(PyValueError::new_err("invalid location ID for endpoint"));
        }
        let value = py
            .detach(|| self.core.website(endpoint, location_id))
            .map_err(error)?;
        to_python(py, value)
    }

    /// Latest IMS current-conditions analysis for a location id. Same shape as `website()`.
    fn current_analysis(&self, py: Python<'_>, location_id: i16) -> PyResult<Py<PyAny>> {
        self.website(py, "now_analysis", Some(location_id))
    }

    /// Nearest real station observation to a coordinate, or None if no station qualifies.
    ///
    /// Returns `station` (UTC measurement time and nullable sensor readings) and
    /// `distance_km`. Never changes forecast data. Offline mode reads only the cache.
    fn current_observation(
        &self,
        py: Python<'_>,
        latitude: f64,
        longitude: f64,
    ) -> PyResult<Py<PyAny>> {
        if !(-90.0..=90.0).contains(&latitude) || !(-180.0..=180.0).contains(&longitude) {
            return Err(PyValueError::new_err("invalid coordinates"));
        }
        let value = py.detach(|| self.core.current_observation(latitude, longitude));
        let value = serde_json::to_value(value)
            .map_err(|e| WeatherUnavailableError::new_err(e.to_string()))?;
        to_python(py, value)
    }

    /// Unfiltered IMS warnings envelope for all of Israel. Same shape as `website()`.
    fn warnings(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.website(py, "warnings", None)
    }

    /// Radar and satellite image manifest (URLs, not image bytes). Same shape as `website()`.
    fn radar_images(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.website(py, "radar_satellite", None)
    }
}

/// Native Rust extension behind `israel_weather`. Import from `israel_weather` instead.
#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Client>()?;
    m.add(
        "WeatherUnavailableError",
        m.py().get_type::<WeatherUnavailableError>(),
    )?;
    Ok(())
}
