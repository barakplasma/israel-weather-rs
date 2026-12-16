# israel-weather-rs
[![E2E test every 6 hours](https://github.com/barakplasma/israel-weather-rs/actions/workflows/e2e_test.yml/badge.svg)](https://github.com/barakplasma/israel-weather-rs/actions/workflows/e2e_test.yml)
[![Cross-Compile](https://github.com/barakplasma/israel-weather-rs/actions/workflows/cross-compile.yml/badge.svg)](https://github.com/barakplasma/israel-weather-rs/actions/workflows/cross-compile.yml)
[![Test](https://github.com/barakplasma/israel-weather-rs/actions/workflows/test.yml/badge.svg)](https://github.com/barakplasma/israel-weather-rs/actions/workflows/test.yml)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/barakplasma/israel-weather-rs)


Fetches weather forecast xml from the Israel Meteorology Service ims.gov.il and parses it into rust structs, which are then printed to stdout as json.

I scheduled the cross-compiled rust binary to run on my android phone with https://llamalab.com/automate/ and Termux. Termux parses the JSON output to alert me when it's likely to rain in the next 6 hours. Whats nice is that the week forecast is cached so that even if i lose network access,i still know if it will rain near me.

Could also be setup to alert you or run on linux/mac/windows/raspberry pi with another notification wrapper like https://github.com/nikoksr/notify or https://github.com/caronc/apprise

## Help
```
$ weather --help
Usage: weather [OPTIONS]

Options:
  -l, --location <LOCATION>  Location to check weather for (case-insensitive) [default: "Tel Aviv Coast"]
  -n, --next <NEXT>          Check next n hours ahead [default: 6]
  -a, --all                  Ignore location and print all weather data
  -o, --offline              Offline mode: only use the previously cached forecast
      --list-locations       List available location names and exit
      --now <NOW>            Pretend the current time is this RFC 3339 timestamp (e.g. 2025-03-08T23:00:00Z)
  -h, --help                 Print help
  -V, --version              Print version
```

Run `weather --list-locations` to see every location name IMS publishes. An unknown `--location` exits non-zero and lists the valid names.

## Example output
`ForecastTime` is Israel local time (`Asia/Jerusalem`) with its UTC offset. `Rain` is in mm.

> **Heads up:** the IMS XML the CLI reads is a *6-hourly sample* of IMS's hourly forecast. Every value, `Rain` included, is for that one hour only (not a 6 hour total), and `MinTemp`/`MaxTemp` are just that hour's rounded temperature. Rain that falls between samples doesn't show up here. `weather serve` uses IMS's hourly data instead (see below).
```json
[
  {
    "ForecastTime": "2026-10-01T03:00:00+03:00",
    "Temperature": 22.6,
    "RelativeHumidity": 70.0,
    "WindSpeed": 5.0,
    "Rain": 0.0,
    "WindDirection": 135.0,
    "DewPointTemp": 17.0,
    "HeatStress": 20.7,
    "HeatStressLevel": 0.0,
    "FeelsLike": 22.6,
    "WindChill": 24.0,
    "WeatherCode": 1230,
    "WeatherCodeEnglish": "Cloudy",
    "MinTemp": 23.0,
    "MaxTemp": 23.0,
    "UvIndex": 0.0,
    "UvIndexMax": 0.0
  }
]
```

## Installation

### Option 1: cargo-binstall (downloads pre-built binary, no compilation)

```sh
cargo binstall israel-weather-rs
```

Install `cargo-binstall` first if you don't have it: `cargo install cargo-binstall`

### Option 2: Download a pre-built binary manually (no Rust required)

Grab the latest binary for your platform from the [releases page](https://github.com/barakplasma/israel-weather-rs/releases):

| Platform | File |
|---|---|
| Linux x86_64 | `weather-x86_64-unknown-linux-gnu` |
| macOS Apple Silicon | `weather-aarch64-apple-darwin` |
| macOS Intel | `weather-x86_64-apple-darwin` |
| Windows | `weather-x86_64-pc-windows-msvc.exe` |
| Android / ARM (Termux) | `weather-aarch64-linux-android` |
| ARM Linux (Pi etc.) | `weather-armv7-unknown-linux-gnueabihf` |

Then make it executable and move it onto your PATH:
```sh
chmod +x weather-*
mv weather-* ~/.local/bin/weather
```

### Option 3: Build and install with Cargo (compiles from source)

```sh
cargo install --git https://github.com/barakplasma/israel-weather-rs
```

The `weather` binary is installed to `~/.cargo/bin/` (make sure that's on your `$PATH`).

### Option 4: Build from source

```sh
git clone https://github.com/barakplasma/israel-weather-rs
cd israel-weather-rs
cargo install --path .
```

## Python client (optional)

The native `israel_weather` package uses the Rust library without a server. See [Python bindings](docs/python-bindings.md). Install it with `pip install israel-weather-rs`. Wheels cover Linux x86_64/aarch64, macOS arm64/x86_64 and Windows x86_64 on Python 3.10+.

## Web server (optional)

Build with the `server` feature to get `weather serve`. It refreshes the IMS forecast on a cron schedule and serves a web UI plus weather APIs that existing clients already speak. Pre-built binaries are published as `weather-server-<target>` on the releases page.

```sh
weather serve --listen 0.0.0.0:8080 --schedule "7 * * * *"
# open http://localhost:8080 (forecast) or http://localhost:8080/status (server status)
```

Building it yourself: the web UI is a [Leptos](https://leptos.dev) app in `web/`, compiled to WebAssembly with [trunk](https://trunkrs.dev) and embedded in the binary, so build it first:

```sh
rustup target add wasm32-unknown-unknown
cargo install trunk --locked
(cd web && trunk build --release)
cargo build --release --features server
```

Release builds refuse to build without `web/dist`; debug builds and tests embed a placeholder page instead. After a UI change, run `trunk build` again and rebuild the server.

```mermaid
flowchart LR
  IMS[(ims.gov.il XML)] -->|cron refresh| Cache[on-disk cache]
  Cache --> Parse[parse + Asia/Jerusalem times]
  JSON[(IMS website JSON<br/>hourly forecast + warnings)] -->|cron refresh| Snap
  Parse --> Snap[in-memory snapshot<br/>hourly rows, warnings]
  Snap --> OM["/v1/forecast, /v1/search<br/>Open-Meteo compatible"]
  Snap --> MET["/weatherapi/locationforecast/2.0/compact<br/>MET Norway compatible"]
  Snap --> Extras["/api/ims<br/>warnings, country forecast"]
  Snap --> Status["/api/status"]
  Types[["weather-api crate<br/>shared response types"]] -.- OM & Extras & Status
  UI["web UI (Leptos/WASM, embedded)"] -->|fetch| OM & Extras & Status
  UI -->|"POST on page load"| Refresh["/api/refresh<br/>background refresh if stale"]
  Refresh -->|"5 min floor, backoff, one at a time"| Snap
  Types -.- UI
```

The server serializes, and the web UI deserializes, the same structs from `crates/weather-api`, so a change to a response shape fails to compile on the side that wasn't updated.

| Endpoint | Compatible with | Notes |
|---|---|---|
| `/` | | Web UI: location search, "near me", IMS warnings, 24h condition strip with rain bars and start/end times, week list with per-day graphs; tap or drag any chart for hourly values. Shows when the data was last fetched ("Updated ... (12 min ago)"). Installable (PWA) and works offline with the last forecast viewed |
| `/status` | | Status page for `/api/status`, refreshing every 30 s |
| `/openapi.json` | | OpenAPI 3.1 schema, generated from the handlers and wire types |
| `/v1/forecast?latitude=..&longitude=..` | [Open-Meteo](https://open-meteo.com/en/docs) | `hourly`, `daily`, `current`, `current_weather`, `timezone` (`GMT`, `auto`, IANA), `timeformat`, `forecast_days`, `past_days`, temperature/wind/precipitation units |
| `/v1/forecast?..&hourly=ims_weather_code` (and `daily=`) | extension | The IMS weather code, finer than WMO ("Hot", "Dust", "Windy", "Frost"). Open-Meteo itself rejects this name; other clients never see it unless they ask. Daily values are IMS's own daily code on Israel days, else the day's most frequent hourly code |
| `/v1/search?name=..&count=..` | [Open-Meteo geocoding](https://open-meteo.com/en/docs/geocoding-api) | The IMS locations, case-insensitive, name-prefix matches first. `results` is omitted when nothing matches |
| `/api/ims?latitude=..&longitude=..` | | Nearest IMS location (and distance), its active and upcoming `warnings`, today's written `country_forecast` |
| `POST /api/refresh` | | Called by the web UI on page load. If the last refresh is older than `--max-age-minutes` it starts one in the background and returns at once with `fetched_at` and `refreshing`, so the page shows data immediately and reloads when `fetched_at` changes |
| `/api/status`, `/healthz` | | Data loaded (hourly rows by source, forecast range), cache files, last 24 refreshes with per-source errors, per-route request counts/latency, version/commit/memory. Health check is 503 until data is loaded |
| `/weatherapi/locationforecast/2.0/compact?lat=..&lon=..` (and `/complete`) | [MET Norway](https://api.met.no/weatherapi/locationforecast/2.0/documentation) | GeoJSON `timeseries` with `instant`, `next_1_hours`, `next_6_hours`, `next_12_hours`. Sends `Last-Modified`/`Expires` |

### IMS website-compatible endpoints

See the [architecture specification](docs/architecture-spec.md) for the two read models and compatibility contracts.

The server also exposes the JSON envelopes used by [py-weatheril](https://github.com/t0mer/py-weatheril), without requiring Python. Use `en` or `he` and an IMS location ID (e.g. 2):

| GET path | Data |
|---|---|
| `/{language}/now_analysis/{lid}` | Current IMS analysis (not a station observation) |
| `/{language}/full_forecast_data/{lid}` | Native per-location hourly/daily forecast |
| `/{language}/locations_info` | Location metadata |
| `/{language}/warnings`, `/{language}/warnings_metadata` | Raw warnings and warning dictionaries |
| `/{language}/weather_codes`, `/{language}/wind_directions` | Code dictionaries |
| `/{language}/regions`, `/{language}/sea_regions` | Region metadata |
| `/{language}/radar_satellite` | Radar/satellite frame manifest (no image downloads) |

These routes preserve upstream field names, missing-value sentinels and JSON nesting. They are provisional until live integration testing; they are not the separately normalized API proposed in the [endpoint reference](docs/ims-website-api.md). The English per-location forecast can reuse the existing bulk JSON cache. Other requests use a bounded, language-specific, on-demand disk cache: 5 minutes for current/warnings/radar, 1 hour for forecasts, 24 hours for dictionaries. Stale valid data is served when upstream fails, with `X-IMS-Fetched-At` and `X-IMS-Stale` headers. Offline mode never fetches remotely; `--ims-json false` disables these routes (503). Unknown location IDs return 404; invalid language returns 400. See the OpenAPI document for paths.

Existing Open-Meteo current/current_weather responses can best-effort enrich matching-hour fields from fresh IMS current analysis. A one-second wait budget, field validation and forecast fallback protect existing clients. Offline mode uses matching-hour cached analysis (even if its refresh TTL elapsed) without network requests; otherwise it retains the forecast. The existing `/api/ims` response also optionally includes `current_analysis` with the typed IMS-specific fields (such as PM10 and wave height); it is omitted on fallback. Hourly/daily and MET Norway forecasts remain unchanged.

**Actual station observations:** `/api/ims` also includes an optional `observation` containing the nearest automatic station (within 8 km), its distance, UTC measurement time, and measured ten-minute rain, temperature, humidity and wind where present. The bulk IMS observation file is checked independently every five minutes; the station catalog is cached for a day. The IMS feed timestamps are fixed UTC+2 year-round and publication can lag about 30 minutes. Samples older than 45 minutes or in the future are excluded. Positive measured rain can change the web UI's current icon, labeled as nearby observed rain; zero/missing rain never clears a forecast. Hourly/daily forecasts and compatibility APIs remain forecast-based. The data is provided by [IMS](https://ims.gov.il/en/CurrentDataXML), subject to its terms of use; it has only initial quality control.

Data sources, refreshed together on the schedule:

| Source | What it gives | If it fails |
|---|---|---|
| XML `isr_cities_1week_6hr_forecast.xml` (official, ETag-cached, gzip) | locations and a 6-hourly sample of the forecast, ~9 days | previous data is kept |
| `ims.gov.il/en/ims_full_forecast_data` (the IMS website's own JSON) | **real hourly** forecast for 7 days: rain, rain chance, gusts, UV, IMS daily min/max, written country forecast | last good copy (also saved on disk), otherwise XML only |
| `ims.gov.il/en/warnings` (+ `warnings_metadata`, `locations_info`) | IMS warnings (heat, flash floods, high seas, ...) matched to each location's land and sea region, general public only | last good copy |

The website JSON endpoints are undocumented, so parsing is lenient and every part falls back independently. `--ims-json false` turns them off.

How IMS data is adapted:
- Coordinates resolve to the **nearest IMS location**. Requests more than 100 km from any IMS location get a 400.
- Hourly rows come straight from IMS's hourly JSON. Beyond its 7 days, or without it, hours between the 6-hourly XML samples are **linearly interpolated** (rain as an hourly rate), with the weather code from the nearest sample. `/api/status` counts how many rows are each.
- IMS weather codes are mapped to [WMO codes](https://open-meteo.com/en/docs#weather_variable_documentation) (Open-Meteo) and MET `symbol_code`s, using day/night variants from the sun's position.
- Rain chance and gusts are served as Open-Meteo `precipitation_probability` / `wind_gusts_10m` (and daily maxima) and MET `probability_of_precipitation` / `wind_speed_of_gust`. They're `null`/omitted for interpolated hours.
- Fields IMS doesn't provide (pressure, cloud cover, ...) are omitted. Hours outside the forecast range are `null` in Open-Meteo responses.
- Wind speed from IMS is km/h. MET responses convert it to m/s.

Compatibility is checked in CI (`.github/workflows/compat.yml`) by running real third-party clients against a live server: [omgo](https://github.com/HectorMalot/omgo) (Go, Open-Meteo), [open-meteo](https://github.com/frenck/python-open-meteo) (Python, used by Home Assistant's Open-Meteo integration, forecast and geocoding), [PyMetno](https://github.com/Danielhiversen/pyMetno) (Home Assistant's Met.no integration) and [metno-locationforecast](https://github.com/Rory-Sullivan/metno-locationforecast). The tests are in `compat/`; run them locally with `WEATHER_BASE_URL=http://127.0.0.1:8080`. Open-Meteo's official SDKs (`openmeteo-requests` and friends) are not supported: they only speak FlatBuffers.

Server settings (flags or env vars):

| Flag | Env | Default |
|---|---|---|
| `--listen` | `WEATHER_LISTEN` | `127.0.0.1:8080` |
| `--schedule` | `WEATHER_SCHEDULE` | `0 7 * * * *` (hourly at :07, Israel time; 5 or 6 field cron) |
| `--max-age-minutes` | `WEATHER_MAX_AGE_MINUTES` | `15`. Opening the web page or calling an MCP tool starts a background refresh if the last one is older than this many minutes (stale-while-revalidate); `0` means cron schedule only |
| `--offline` | | only use cached copies |
| `--ims-json` | `WEATHER_IMS_JSON` | `true`; `false` = XML only |
| `--mcp` | `WEATHER_MCP` | `true`: serve MCP at `/mcp`; `false` leaves it out |
| `--mcp-allowed-hosts` | `WEATHER_MCP_ALLOWED_HOSTS` | empty: any `Host` header. A comma-separated list (for example `weather.example.com,localhost`) rejects other hosts on `/mcp`, to guard against DNS rebinding |

`WEATHER_URL`, `WEATHER_IMS_BASE_URL` (default `https://ims.gov.il/en`), `WEATHER_CACHE_DIR` and `RUST_LOG` (default `info` for the server) apply as well. The server shuts down cleanly on SIGTERM, so it works fine as a Kubernetes Deployment with `/healthz` as its probe.

### Docs

`weather serve` also serves its docs, generated from the code: `/docs/` (this README and `docs/` rendered, an API reference built from the OpenAPI document and the MCP tool definitions, and the CLI help), `/llms.txt` and `/openapi.json`. `weather docs --out site` writes the same files. The [docs site](https://barakplasma.github.io/israel-weather-rs/) adds rustdoc and the Python API docs.

### MCP server (for AI assistants)

The same build has a built-in [Model Context Protocol](https://modelcontextprotocol.io) server, so an assistant such as Claude can ask for Israeli forecasts directly. It reads the same cached data as the web UI and never calls IMS per tool call. Its tools are all read-only:

| Tool | What it returns |
|---|---|
| `search_locations` | IMS forecast locations by name (prefix matches first), or all of them |
| `get_forecast` | hourly forecast from the current hour (1 to 168 hours), a rain summary and daily summaries, for a location name or coordinates |
| `get_warnings` | active IMS warnings for a location's region, or for all of Israel |
| `get_country_forecast` | IMS's written forecast for the whole country |
| `get_current_conditions` | the latest IMS analysis and nearest station observation for a place |

Two ways to run it:

- **Streamable HTTP** on `weather serve` at `/mcp` (stateless, JSON responses, so it works behind a load balancer, a Kubernetes Service or a Cloudflare Tunnel with any number of replicas). Point a remote MCP client at `https://your-host/mcp`.
- **stdio** with `weather mcp`, for clients that start the server themselves. It loads the forecast on start and refreshes it on `--schedule`; logs go to stderr.

```json
{
  "mcpServers": {
    "israel-weather": { "command": "weather", "args": ["mcp"] }
  }
}
```

`weather mcp` takes `--schedule`, `--max-age-minutes`, `--ims-json` and `--offline` like `weather serve`.

### Refreshing and being polite to IMS

Every download from IMS goes through one refresh that runs one at a time, whether the cron schedule or a page load asked for it. The server itself enforces:

- at most one bulk download (the XML plus the IMS JSON feeds) per 5 minutes, whatever `--schedule` or `--max-age-minutes` say;
- exponential backoff when a source fails: 10, 20, 40, then 60 minutes between attempts, reset after a clean run;
- a per-endpoint cache time (5 minutes, 1 hour or 24 hours) and one shared lock for the IMS-website-compatible routes;
- a `User-Agent` of `israel-weather-rs/<version> (+https://github.com/barakplasma/israel-weather-rs)` on every request to IMS.

`--max-age-minutes` only decides when a page load asks for a refresh; the limits above decide whether IMS is actually called.

### Caching and CDNs

Public responses carry a short browser `Cache-Control` and a `CDN-Cache-Control` with `stale-while-revalidate` and `stale-if-error`, so a CDN keeps serving a copy if the server is briefly down. The web UI adds `v=<fetched_at>` to its forecast requests, so a refresh is never hidden behind a cached copy. Cloudflare needs a Cache Rule before it caches any of the JSON; see [Caching and IMS protection](docs/caching.md) for the header table and the setup.

## Environment variables

These override compiled-in defaults without requiring a rebuild:

| Variable | Default | Purpose |
|---|---|---|
| `WEATHER_URL` | IMS forecast XML URL | Use a mirror or local file if the IMS URL changes |
| `WEATHER_CACHE_DIR` | system temp dir | Change where the downloaded XML is cached |
| `RUST_LOG` | `warn` | Log verbosity (JSON logs go to stderr), e.g. `RUST_LOG=trace` |

Example:
```sh
WEATHER_URL=https://mirror.example.com/forecast.xml weather -l "Haifa"
WEATHER_CACHE_DIR=/var/cache/weather weather --offline
```

## Get Started with Dev
1. Get rust via rustup
1. `cargo run`
1. `cargo test --all-features` (offline, uses the bundled `isr_cities_1week_6hr_forecast.xml` fixture)
1. `cargo run --features server -- serve` for the web server
1. `cargo test -- --ignored` (network tests that hit ims.gov.il)
1. profit

Also check out the github action. im proud of the CI there.

## Running on Android: with help from llamalab automate
I used https://llamalab.com/automate/ [Google Play Store link](https://play.google.com/store/apps/details?id=com.llamalab.automate&referrer=utm_source%3Dhomepage) to run the Android build of this on my android phone on a schedule in order to notify me of expected upcoming rain even when my phone is offline.

I use the [termux/termux-tasker](https://github.com/termux/termux-tasker) [plugin in llamalabs automate](https://llamalab.com/automate/doc/block/plugin_setting.html) to run the latest Android release on a schedule, and to use the Speak and Notifications blocks of Automate.

The [flow file](./barakplasma_israel-weather-rs.flo) can be imported in the Automate app after you setup termux-tasker with it's permissions.

![flow-preview](./barakplasma-israel-weather-rs.png)

![notification-example](./Screenshot_2023-03-01-16-50-49-219_com.llamalab.automate.jpg)
