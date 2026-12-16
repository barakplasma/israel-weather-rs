//! The OpenAPI document, generated from the handlers' `#[utoipa::path]` and the wire types'
//! `ToSchema` derives, so it cannot drift from the code. Served at `/openapi.json`.

use axum::Json;
use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "israel-weather-rs",
        description = "IMS forecasts behind Open-Meteo and MET Norway compatible APIs"
    ),
    paths(
        super::openmeteo::forecast,
        super::metno::compact,
        super::metno::complete,
        super::healthz,
        super::api::search,
        super::api::extras,
        super::api::status,
        super::api::refresh_if_stale,
        super::ims_website::current,
        super::ims_website::forecast,
        super::ims_website::locations,
        super::ims_website::warnings,
        super::ims_website::warnings_metadata,
        super::ims_website::weather_codes,
        super::ims_website::wind_directions,
        super::ims_website::regions,
        super::ims_website::sea_regions,
        super::ims_website::radar_satellite,
    ),
    components(schemas(weather_api::ApiError))
)]
struct Doc;

pub async fn openapi() -> Json<utoipa::openapi::OpenApi> {
    Json(document())
}

/// The OpenAPI document served at `/openapi.json`.
pub fn document() -> utoipa::openapi::OpenApi {
    Doc::openapi()
}

#[cfg(test)]
mod tests {
    use crate::server::test_support::*;

    /// Every `.route(...)` path in the router, read from its source so a new route can't be
    /// added without documenting it. `/openapi.json`, `/llms.txt` and `/docs` are the docs
    /// themselves; `/mcp` is MCP, which lists its own tools.
    fn router_paths() -> Vec<String> {
        let source = include_str!("mod.rs");
        let start = source.find("fn router_with_mcp(").expect("router function");
        let body = &source[start..start + source[start..].find("\n}\n").expect("function end")];
        body.split(".route(")
            .skip(1)
            .map(|call| call.split('"').nth(1).expect("route path").to_string())
            .filter(|path| !path.starts_with("/docs") && path != "/llms.txt")
            .filter(|path| path != "/openapi.json")
            .collect()
    }

    #[tokio::test]
    async fn every_route_is_documented() {
        let (status, doc) = get_json(state_at("2026-09-30T12:00:00Z"), "/openapi.json").await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let paths = router_paths();
        assert!(paths.len() >= 18, "router paths not found: {paths:?}");
        for path in &paths {
            let item = &doc["paths"][path.as_str()];
            assert!(
                item["get"].is_object() || item["post"].is_object(),
                "{path} missing from /openapi.json"
            );
        }
        assert!(doc["components"]["schemas"]["Forecast"].is_object());
    }
}
