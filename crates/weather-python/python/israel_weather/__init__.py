"""Israel Meteorological Service (IMS) forecasts, warnings and observations.

Two APIs share one native Rust client and disk cache:

- ``Client``: the native client. Returns plain dicts and lists.
- ``WeatherIL``: drop-in replacement for py-weatheril's ``WeatherIL``. Returns dataclasses.

Docs: https://github.com/barakplasma/israel-weather-rs/blob/master/docs/python-bindings.md
"""

from ._native import Client, WeatherUnavailableError
from .compat import Daily, Forecast, Hourly, RadarSatellite, Warning, Weather, WeatherIL

__all__ = [
    "Client",
    "Daily",
    "Forecast",
    "Hourly",
    "RadarSatellite",
    "Warning",
    "Weather",
    "WeatherIL",
    "WeatherUnavailableError",
]
