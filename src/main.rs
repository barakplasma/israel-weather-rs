#![allow(linker_messages)] // cross's aarch64 linker wrapper traces to stderr; CI denies warnings.

use std::process::ExitCode;

use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use tracing::debug;

/// Downloads and Caches Israeli weather forecast from https://ims.gov.il and prints the next forecast for a location as json
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Location to check weather for (case-insensitive)
    #[arg(short, long, default_value_t = String::from("Tel Aviv Coast"))]
    location: String,

    /// Check next n hours ahead
    #[arg(short, long, default_value_t = 6)]
    next: u8,

    /// Ignore location and print all weather data
    #[arg(short, long, default_value_t = false)]
    all: bool,

    /// Offline mode: only use the previously cached forecast
    #[arg(short, long, default_value_t = false, global = true)]
    offline: bool,

    /// List available location names and exit
    #[arg(long, default_value_t = false, conflicts_with = "all")]
    list_locations: bool,

    /// Pretend the current time is this RFC 3339 timestamp (e.g. 2025-03-08T23:00:00Z)
    #[arg(long, value_parser = parse_now)]
    now: Option<DateTime<Utc>>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run a web server with a web UI, Open-Meteo and MET Norway compatible APIs, and an MCP
    /// endpoint at /mcp
    #[cfg(feature = "server")]
    Serve(ServeArgs),
    /// Run an MCP server over stdin/stdout, for MCP clients that start it themselves
    #[cfg(feature = "server")]
    Mcp(DataArgs),
    /// Write the docs site (llms.txt, openapi.json and docs/), the same docs `serve` has at
    /// /docs, to a directory
    #[cfg(feature = "server")]
    Docs(DocsArgs),
}

#[cfg(feature = "server")]
#[derive(clap::Args, Debug)]
struct DocsArgs {
    /// Directory to write to
    #[arg(long, default_value = "site")]
    out: std::path::PathBuf,

    /// Extra link on every page, as LABEL=URL (URL relative to docs/). Repeatable
    #[arg(long = "nav", value_parser = parse_nav)]
    nav: Vec<(String, String)>,
}

#[cfg(feature = "server")]
fn parse_nav(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(label, url)| (label.to_string(), url.to_string()))
        .ok_or_else(|| "expected LABEL=URL".to_string())
}

/// `weather --help` and every subcommand's help, as Markdown for the docs.
#[cfg(feature = "server")]
fn cli_help() -> String {
    use clap::CommandFactory;
    let mut command = Args::command();
    let mut out = format!(
        "# Command line\n\n```text\n{}\n```\n",
        command.render_long_help()
    );
    for sub in command.get_subcommands_mut() {
        let name = sub.get_name().to_string();
        out += &format!(
            "\n## weather {name}\n\n```text\n{}\n```\n",
            sub.render_long_help()
        );
    }
    out
}

#[cfg(feature = "server")]
fn docs(args: DocsArgs) -> Result<(), Box<dyn std::error::Error>> {
    let nav: Vec<(&str, &str)> = args
        .nav
        .iter()
        .map(|(label, url)| (label.as_str(), url.as_str()))
        .collect();
    israel_weather_rs::server::docs::write_site(&args.out, &nav)?;
    Ok(())
}

#[cfg(feature = "server")]
#[derive(clap::Args, Debug)]
struct ServeArgs {
    /// Address to listen on
    #[arg(long, env = "WEATHER_LISTEN", default_value = "127.0.0.1:8080")]
    listen: std::net::SocketAddr,

    /// Serve the MCP tools (Streamable HTTP) at /mcp
    #[arg(long, env = "WEATHER_MCP", default_value_t = true, action = clap::ArgAction::Set)]
    mcp: bool,

    /// Host header values /mcp accepts, comma-separated (e.g. "weather.example.com"). Empty
    /// accepts any host: the tools only read public forecast data
    #[arg(long, env = "WEATHER_MCP_ALLOWED_HOSTS", value_delimiter = ',')]
    mcp_allowed_hosts: Vec<String>,

    #[command(flatten)]
    data: DataArgs,
}

/// How the forecast is kept up to date.
#[cfg(feature = "server")]
#[derive(clap::Args, Debug)]
struct DataArgs {
    /// Cron expression (Israel time) for refreshing the forecast.
    /// 5 fields ("7 * * * *") or 6 with seconds ("0 7 * * * *")
    #[arg(long, env = "WEATHER_SCHEDULE", default_value = israel_weather_rs::server::DEFAULT_SCHEDULE)]
    schedule: String,

    /// A page load or MCP tool call starts a background refresh if the last refresh is older
    /// than this many minutes (it keeps getting the loaded data meanwhile). 0 turns that off (cron
    /// schedule only)
    #[arg(long, env = "WEATHER_MAX_AGE_MINUTES", default_value_t = 15)]
    max_age_minutes: u32,

    /// Also use the IMS website's JSON: real hourly forecast (rain chance, gusts) and warnings.
    /// The XML forecast is always fetched and used as the fallback
    #[arg(long, env = "WEATHER_IMS_JSON", default_value_t = true, action = clap::ArgAction::Set)]
    ims_json: bool,
}

#[cfg(feature = "server")]
impl DataArgs {
    fn options(self, offline: bool) -> israel_weather_rs::server::DataOptions {
        israel_weather_rs::server::DataOptions {
            schedule: self.schedule,
            refresh: israel_weather_rs::server::RefreshOptions {
                offline,
                ims_json: self.ims_json,
            },
            max_age_minutes: self.max_age_minutes,
        }
    }
}

/// Run `server` on a Tokio runtime with logging and error reporting set up.
#[cfg(feature = "server")]
fn run_server<F>(schedule: &str, server: F) -> Result<(), Box<dyn std::error::Error>>
where
    F: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
{
    // Validate before starting the runtime so typos fail fast.
    israel_weather_rs::server::parse_schedule(schedule)?;
    // Before the runtime: the SDK's transport thread must not start inside it.
    let sentry = israel_weather_rs::server::error_reporting::init();
    // Logs go to stderr, so stdout stays free for `weather mcp`.
    israel_weather_rs::server::telemetry::init("info", sentry.is_some());
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(server);
    // Flush to Rustrak (2 s cap).
    drop(sentry);
    result
}

#[cfg(feature = "server")]
fn serve(args: ServeArgs, offline: bool) -> Result<(), Box<dyn std::error::Error>> {
    let schedule = args.data.schedule.clone();
    let mcp = args
        .mcp
        .then(|| israel_weather_rs::server::mcp::HttpOptions {
            allowed_hosts: args
                .mcp_allowed_hosts
                .into_iter()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .collect(),
        });
    run_server(
        &schedule,
        israel_weather_rs::server::serve(israel_weather_rs::server::ServeOptions {
            listen: args.listen,
            data: args.data.options(offline),
            mcp,
        }),
    )
}

#[cfg(feature = "server")]
fn mcp(args: DataArgs, offline: bool) -> Result<(), Box<dyn std::error::Error>> {
    let schedule = args.schedule.clone();
    run_server(
        &schedule,
        israel_weather_rs::server::serve_mcp_stdio(args.options(offline)),
    )
}

fn parse_now(s: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("expected an RFC 3339 timestamp: {e}"))
}

fn run(args: Args) -> Result<String, Box<dyn std::error::Error>> {
    let weather_data = israel_weather_rs::get_israeli_weather_forecast(args.offline)?;

    if args.list_locations {
        return Ok(israel_weather_rs::location_names(&weather_data).join("\n"));
    }

    let json = if args.all {
        serde_json::to_string_pretty(&weather_data)?
    } else {
        let desired_location = israel_weather_rs::find_location(&args.location, &weather_data)?;
        let next_forecasts = israel_weather_rs::forecasts_for_location_for_next_n_hours(
            args.next,
            desired_location,
            args.now.unwrap_or_else(Utc::now),
        );
        debug!("{:?}", next_forecasts);
        serde_json::to_string_pretty(&next_forecasts)?
    };
    Ok(json)
}

fn main() -> ExitCode {
    let args = Args::parse();
    #[cfg(feature = "server")]
    let _ = israel_weather_rs::server::docs::CLI_HELP.set(cli_help());
    let result = match args.command {
        #[cfg(feature = "server")]
        Some(Command::Serve(serve_args)) => serve(serve_args, args.offline).map(|()| String::new()),
        #[cfg(feature = "server")]
        Some(Command::Mcp(data_args)) => mcp(data_args, args.offline).map(|()| String::new()),
        #[cfg(feature = "server")]
        Some(Command::Docs(docs_args)) => docs(docs_args).map(|()| String::new()),
        None => {
            israel_weather_rs::init_logging();
            run(args)
        }
    };
    match result {
        Ok(output) if output.is_empty() => ExitCode::SUCCESS,
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
