from os import PathLike
from typing import Any, Literal, TypedDict
from .compat import Daily as Daily, Forecast as Forecast, Hourly as Hourly, RadarSatellite as RadarSatellite, Warning as Warning, Weather as Weather, WeatherIL as WeatherIL

class WeatherUnavailableError(RuntimeError): ...

class Location(TypedDict):
    location_id: int
    name: str
    latitude: float
    longitude: float
    elevation: float

class HourlyPoint(TypedDict):
    time: str
    temperature: float
    relative_humidity: float
    dew_point: float
    feels_like: float
    wind_speed: float
    wind_gust: float | None
    wind_direction: float
    uv_index: float | None
    uv_index_max: float | None
    precipitation: float
    precipitation_probability: float | None
    weather_code: int
    source: Literal["ims", "interpolated"]

class DailySummary(TypedDict):
    date: str
    min_temp: float | None
    max_temp: float | None
    weather_code: int | None
    uv_index_max: float | None

class NormalizedForecast(TypedDict):
    location_id: int
    hourly: list[HourlyPoint]
    daily: list[DailySummary]
    native_fetched_at: str | None
    native_stale: bool | None

class WebsiteResult(TypedDict):
    payload: dict[str, Any]
    fetched_at: str
    stale: bool

class StationObservation(TypedDict):
    station_id: int
    station_name: str
    latitude: float
    longitude: float
    observed_at: str
    rain_mm_10min: float | None
    temperature_c: float | None
    relative_humidity_pct: float | None
    wind_kmh: float | None

class NearbyObservation(TypedDict):
    station: StationObservation
    distance_km: float

class Client:
    def __init__(self, language: Literal["en", "he"] = "en", cache_dir: str | PathLike[str] | None = None, offline: bool = False, base_url: str | None = None, xml_url: str | None = None, cache_expiration_in_sec: int | None = None) -> None: ...
    def refresh(self) -> int: ...
    def locations(self) -> list[Location]: ...
    def forecast(self, location_id: int) -> NormalizedForecast: ...
    def current_analysis(self, location_id: int) -> WebsiteResult: ...
    def current_observation(self, latitude: float, longitude: float) -> NearbyObservation | None: ...
    def warnings(self) -> WebsiteResult: ...
    def radar_images(self) -> WebsiteResult: ...
    def website(self, endpoint: str, location_id: int | None = None) -> WebsiteResult: ...
