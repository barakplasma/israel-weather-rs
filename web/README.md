# weather-web

The web UI for `weather serve`: a [Leptos](https://leptos.dev) client-side app compiled to WebAssembly with [trunk](https://trunkrs.dev). It calls the server's Open-Meteo compatible API (`/v1/forecast`, `/v1/search`) and `/api/status`, using the response types from the shared `weather-api` crate. The server binary embeds the built files, so there is nothing separate to deploy.

## Build

```sh
rustup target add wasm32-unknown-unknown
cargo install trunk --locked
cd web && trunk build --release   # writes web/dist
cd .. && cargo build --release --features server
```

`build.rs` embeds `web/dist`, or the directory in `WEATHER_WEB_DIST` if set. Release builds fail without it; debug builds and tests embed a placeholder page. After a UI change, run `trunk build` again and rebuild the server. CI builds it the same way (`.github/actions/build-web`).

## Layout

- `src/main.rs`: app entry and routing
- `src/forecast.rs`, `src/charts.rs`, `src/icons.rs`: forecast page, charts and weather icons
- `src/status.rs`: server status page (`/status`)
- `src/model.rs`: view models built from the `weather-api` types
- `public/`: PWA manifest, service worker and icons, copied as-is by trunk
