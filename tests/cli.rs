//! End-to-end tests of the `weather` binary against the bundled fixture, no network needed.

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("isr_cities_1week_6hr_forecast.xml")
}

fn weather(args: &[&str]) -> Output {
    let cache = std::env::temp_dir().join(format!("weather-cli-test-{}", std::process::id()));
    Command::new(env!("CARGO_BIN_EXE_weather"))
        .args(args)
        .env("WEATHER_URL", fixture())
        .env("WEATHER_CACHE_DIR", cache)
        .env_remove("RUST_LOG")
        .output()
        .expect("failed to run weather binary")
}

fn stdout_json(out: &Output) -> serde_json::Value {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("stdout should be json")
}

#[test]
fn next_forecasts_for_location() {
    let out = weather(&[
        "-l",
        "tel aviv coast",
        "-n",
        "12",
        "--now",
        "2026-09-30T18:45:00Z",
    ]);
    let json = stdout_json(&out);
    let forecasts = json.as_array().unwrap();
    assert_eq!(forecasts.len(), 2);
    assert_eq!(forecasts[0]["ForecastTime"], "2026-10-01T03:00:00+03:00");
    assert!(forecasts[0]["WeatherCodeEnglish"].is_string());
}

#[test]
fn all_prints_every_location() {
    let json = stdout_json(&weather(&["--all"]));
    let locations = json["Location"].as_array().unwrap();
    assert!(locations.len() > 10);
}

#[test]
fn list_locations() {
    let out = weather(&["--list-locations"]);
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let names: Vec<&str> = stdout.lines().collect();
    assert_eq!(names[0], "Jerusalem");
    assert!(names.contains(&"Tel Aviv Coast"));
}

#[test]
fn unknown_location_fails_with_helpful_message() {
    let out = weather(&["-l", "Atlantis"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("\"Atlantis\" not found"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("Jerusalem"), "stderr: {stderr}");
}

#[test]
fn invalid_now_is_rejected() {
    let out = weather(&["--now", "tomorrow"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("RFC 3339"));
}

/// `weather mcp` speaks MCP over stdin/stdout, logging only to stderr.
#[cfg(feature = "server")]
#[test]
fn mcp_over_stdio() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let cache = std::env::temp_dir().join(format!("weather-mcp-test-{}", std::process::id()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_weather"))
        .args(["mcp", "--ims-json", "false", "--max-age-minutes", "0"])
        .env("WEATHER_URL", fixture())
        .env("WEATHER_CACHE_DIR", cache)
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to run weather mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut call = |message: serde_json::Value| -> Option<serde_json::Value> {
        writeln!(stdin, "{message}").unwrap();
        message.get("id")?;
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        Some(serde_json::from_str(&line).expect("stdout should be one JSON-RPC message per line"))
    };

    let init = call(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                   "clientInfo": {"name": "cli-test", "version": "0"}}
    }))
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "israel-weather-rs");
    call(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));

    let tools =
        call(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 5);

    let search = call(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "search_locations", "arguments": {"query": "haifa"}}
    }))
    .unwrap();
    assert_eq!(
        search["result"]["structuredContent"]["locations"][0]["name"],
        "Haifa"
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
}
