# israel-weather-rs (Python)

Israel Meteorological Service (IMS) forecasts, warnings and station observations for Python. A native PyO3 client: no running server, subprocess, or Python HTTP dependency.

```sh
pip install israel-weather-rs
```

Wheels cover Linux x86_64/aarch64, macOS arm64/x86_64 and Windows x86_64 on CPython 3.10 and newer (one abi3 wheel per platform). The package ships type stubs (`py.typed`), and every public class and method has a docstring, so `help(israel_weather.Client)` works.

```python
from israel_weather import Client

client = Client(language="en", cache_dir="/tmp/ims-cache")
print(client.locations())
print(client.forecast(2)["hourly"][0])
print(client.current_analysis(2))
print(client.current_observation(32.0686, 34.8078))
```

Use offline=True to prohibit network calls. XML is loaded lazily; call refresh() to reload it. Normalized forecasts overlay native hourly data on XML, with XML fallback. Native website responses contain payload, fetched_at (UTC ISO 8601) and stale; native fields and sentinels remain intact. Dates and times in normalized results are ISO 8601 strings. locations() returns XML locations; website("locations_info") returns localized metadata. website() supports all ten native endpoints. warnings() returns the unfiltered warning envelope; radar_images() returns the manifest, not image bytes. Missing native data raises WeatherUnavailableError; invalid input raises ValueError. For async applications use asyncio.to_thread. Rust I/O releases the GIL.

Build locally using maturin develop in a virtual environment. CI tests the wheels on Python 3.10 and 3.14 and checks the type stubs with `mypy.stubtest`.

## WeatherIL-compatible API

Change the import to `from israel_weather import WeatherIL`; constructor and four main methods return Weather, Forecast/Daily/Hourly, Warning and RadarSatellite objects. The underlying client is also available as `weather.client` for normalized XML-fallback forecasts and raw endpoint/freshness access. Missing values are None rather than invented zeros; GIF animation and private internals are not supported. Metadata is locale-scoped, offline-safe, and the upstream cache expiration parameter is honored for current, forecast and warnings. See [docs/python-bindings.md](https://github.com/barakplasma/israel-weather-rs/blob/master/docs/python-bindings.md).

`current_observation(latitude, longitude)` returns a nearby real station sample with distance, UTC measurement time and nullable sensor readings, or None when no eligible sample exists. It uses the same bounded observation cache as the server and never changes forecast fields. Offline mode reads only cached data.
