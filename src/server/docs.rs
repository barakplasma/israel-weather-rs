//! Docs generated from the code. `weather serve` serves them and `weather docs` writes them to a
//! directory for GitHub Pages:
//!
//! - `/llms.txt`: an index for language models, built from the crate metadata, the OpenAPI
//!   document and the MCP tool definitions.
//! - `/docs/`: the repository's Markdown files rendered to HTML (each also as `.md`), plus an API
//!   reference built from the OpenAPI document and MCP tool definitions, and the CLI help.
//! - `/openapi.json`: the OpenAPI document, served by the `openapi` module.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::OnceLock;

use axum::extract;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use pulldown_cmark::{CowStr, Event, Options, Parser, Tag};
use serde_json::Value;

/// `weather --help` and each subcommand's help as Markdown. Set by the binary, which owns the
/// clap definitions; the CLI page is left out when unset.
pub static CLI_HELP: OnceLock<String> = OnceLock::new();

const REPO: &str = "https://github.com/barakplasma/israel-weather-rs";

/// The repository's Markdown files: (path in the repository, contents).
const FILES: &[(&str, &str)] = &[
    ("README.md", include_str!("../../README.md")),
    (
        "crates/weather-python/README.md",
        include_str!("../../crates/weather-python/README.md"),
    ),
    (
        "docs/python-bindings.md",
        include_str!("../../docs/python-bindings.md"),
    ),
    (
        "docs/architecture-spec.md",
        include_str!("../../docs/architecture-spec.md"),
    ),
    ("docs/caching.md", include_str!("../../docs/caching.md")),
    (
        "docs/ims-website-api.md",
        include_str!("../../docs/ims-website-api.md"),
    ),
    ("web/README.md", include_str!("../../web/README.md")),
];

/// One docs page.
pub struct Page {
    /// File name without extension: `{slug}.html` and `{slug}.md`.
    pub slug: String,
    /// The first `# ` heading, or the slug.
    pub title: String,
    /// Path in the repository, for pages that are repository files.
    pub source: Option<&'static str>,
    /// Page contents.
    pub markdown: String,
}

/// The page's file name: `README.md` takes its directory's name (`index` at the root).
fn slug(path: &str) -> String {
    let p = Path::new(path);
    match p.file_stem().and_then(|s| s.to_str()) {
        Some("README") => p
            .parent()
            .and_then(|d| d.file_name())
            .and_then(|d| d.to_str())
            .unwrap_or("index")
            .to_string(),
        Some(stem) => stem.to_string(),
        None => path.to_string(),
    }
}

fn title(markdown: &str, fallback: &str) -> String {
    markdown
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .map(|t| t.trim().to_string())
        .unwrap_or_else(|| fallback.to_string())
}

/// Every page: the repository files, the API reference and, when set, the CLI help.
pub fn pages() -> Vec<Page> {
    let mut pages: Vec<Page> = FILES
        .iter()
        .map(|(path, markdown)| {
            let slug = slug(path);
            Page {
                title: title(markdown, &slug),
                slug,
                source: Some(path),
                markdown: markdown.to_string(),
            }
        })
        .collect();
    let api = api_markdown();
    pages.push(Page {
        slug: "api".into(),
        title: title(&api, "api"),
        source: None,
        markdown: api,
    });
    if let Some(help) = CLI_HELP.get() {
        pages.push(Page {
            slug: "cli".into(),
            title: title(help, "cli"),
            source: None,
            markdown: help.clone(),
        });
    }
    pages
}

/// A documented HTTP operation.
pub struct Route {
    pub method: String,
    pub path: String,
    /// The handler's doc comment, as utoipa splits it: the first line.
    pub summary: String,
    /// The rest of the handler's doc comment.
    pub description: String,
    /// The `200` response's description from `#[utoipa::path]`, or else its body type.
    pub response: String,
}

impl Route {
    /// The doc comment's first paragraph on one line, or the `200` response's description for
    /// handlers without a doc comment.
    pub fn short(&self) -> String {
        let paragraph = first_paragraph(&format!("{}\n{}", self.summary, self.description));
        if paragraph.is_empty() {
            self.response.clone()
        } else {
            paragraph
        }
    }
}

/// Every operation in the OpenAPI document, in path order.
pub fn routes() -> Vec<Route> {
    let doc = serde_json::to_value(super::openapi::document()).unwrap_or_default();
    let mut routes = vec![];
    for (path, item) in doc["paths"].as_object().into_iter().flatten() {
        for method in ["get", "post", "put", "patch", "delete"] {
            let op = &item[method];
            if op.is_object() {
                let text = |key: &str| op[key].as_str().unwrap_or("").trim().to_string();
                routes.push(Route {
                    method: method.to_uppercase(),
                    path: path.clone(),
                    summary: text("summary"),
                    description: text("description"),
                    response: response(&op["responses"]["200"]),
                });
            }
        }
    }
    routes
}

/// A response's description, or else the type name from its JSON body's schema reference.
fn response(r: &Value) -> String {
    match r["description"].as_str() {
        Some(d) if !d.trim().is_empty() => d.trim().to_string(),
        _ => r["content"]["application/json"]["schema"]["$ref"]
            .as_str()
            .and_then(|s| s.rsplit('/').next())
            .map(|name| format!("Returns `{name}`."))
            .unwrap_or_default(),
    }
}

/// The MCP tools as `tools/list` returns them (`name`, `description`, `inputSchema`).
pub fn tools() -> Vec<Value> {
    super::mcp::WeatherMcp::tool_definitions()
        .iter()
        .filter_map(|tool| serde_json::to_value(tool).ok())
        .collect()
}

/// The first paragraph on one line: doc comments wrap at 100 columns, sometimes after a hyphen.
fn first_paragraph(text: &str) -> String {
    let paragraph = text.trim().split("\n\n").next().unwrap_or("");
    let mut out = String::new();
    for word in paragraph.split_whitespace() {
        if !out.is_empty() && !out.ends_with('-') {
            out.push(' ');
        }
        out += word;
    }
    out
}

/// The API reference page.
pub fn api_markdown() -> String {
    let mut out = String::from(
        "# API reference\n\nGenerated from the handlers' doc comments through the OpenAPI document \
         ([openapi.json](../openapi.json)) and from the MCP tool definitions.\n\n## HTTP\n",
    );
    for r in routes() {
        let _ = write!(out, "\n### `{} {}`\n\n", r.method, r.path);
        if r.summary.is_empty() {
            let _ = write!(out, "{}\n\n", r.short());
        }
        for part in [&r.summary, &r.description] {
            if !part.is_empty() {
                let _ = write!(out, "{part}\n\n");
            }
        }
    }
    out += "\n## MCP tools\n\nServed over Streamable HTTP at `/mcp` and over stdio by `weather mcp`.\n";
    for tool in tools() {
        let schema = serde_json::to_string_pretty(&tool["inputSchema"]).unwrap_or_default();
        let _ = write!(
            out,
            "\n### `{}`\n\n{}\n\n```json\n{schema}\n```\n",
            tool["name"].as_str().unwrap_or(""),
            tool["description"].as_str().unwrap_or("").trim(),
        );
    }
    out
}

/// `/llms.txt` (<https://llmstxt.org>): links are relative to the site root.
pub fn llms_txt() -> String {
    let mut out = format!(
        "# {}\n\n> {}\n\n## Docs\n\n",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_DESCRIPTION")
    );
    for page in pages() {
        let _ = writeln!(out, "- [{}](docs/{}.md)", page.title, page.slug);
    }
    out += "- [OpenAPI document](openapi.json)\n\n## HTTP API\n\n";
    for r in routes() {
        let _ = writeln!(out, "- `{} {}`: {}", r.method, r.path, r.short());
    }
    out += "\n## MCP tools\n\n";
    for tool in tools() {
        let _ = writeln!(
            out,
            "- `{}`: {}",
            tool["name"].as_str().unwrap_or(""),
            first_paragraph(tool["description"].as_str().unwrap_or(""))
        );
    }
    out
}

/// Resolves `target` against the directory of `from`, both repository paths.
fn resolve(from: &str, target: &str) -> String {
    let mut parts: Vec<&str> = from.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

/// Points a link in a repository file at its docs page, or at GitHub for other files.
fn rewrite(from: &str, dest: &str, image: bool) -> String {
    if dest.contains("://") || dest.starts_with('#') || dest.starts_with("mailto:") {
        return dest.to_string();
    }
    let (target, fragment) = match dest.split_once('#') {
        Some((t, f)) => (t, format!("#{f}")),
        None => (dest, String::new()),
    };
    let path = resolve(from, target);
    if FILES.iter().any(|(p, _)| *p == path) {
        format!("{}.html{fragment}", slug(&path))
    } else if image {
        format!("https://raw.githubusercontent.com/barakplasma/israel-weather-rs/master/{path}")
    } else {
        format!("{REPO}/blob/master/{path}{fragment}")
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const STYLE: &str = "body{font:16px/1.6 system-ui,sans-serif;margin:0;color:#1d2330;background:#fff}\
nav{padding:.75rem 1rem;border-bottom:1px solid #dde;display:flex;flex-wrap:wrap;gap:.25rem 1rem}\
main{max-width:52rem;margin:0 auto;padding:1rem}footer{max-width:52rem;margin:2rem auto;padding:0 1rem;color:#667;font-size:.9em}\
pre{background:#f4f6fb;padding:.75rem;overflow:auto}code{font-size:.92em}table{border-collapse:collapse}\
td,th{border:1px solid #dde;padding:.25rem .5rem}img{max-width:100%}a{color:#1a5fb4}\
@media(prefers-color-scheme:dark){body{background:#0d1320;color:#dde3ee}pre{background:#18203a}a{color:#8cb4ff}}";

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "every other Markdown event passes through unchanged"
)]
/// A page as a standalone HTML document. `extra_nav` adds (label, relative URL) links.
pub fn page_html(page: &Page, pages: &[Page], extra_nav: &[(&str, &str)]) -> String {
    let from = page.source.unwrap_or("docs/page.md");
    let events = Parser::new_ext(
        &page.markdown,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    )
    .map(|event| match event {
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: CowStr::from(rewrite(from, &dest_url, false)),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: CowStr::from(rewrite(from, &dest_url, true)),
            title,
            id,
        }),
        other => other,
    });
    let mut body = String::new();
    pulldown_cmark::html::push_html(&mut body, events);

    let mut nav = String::new();
    for p in pages {
        let _ = write!(nav, "<a href=\"{}.html\">{}</a>", p.slug, escape(&p.title));
    }
    nav += "<a href=\"../llms.txt\">llms.txt</a><a href=\"../openapi.json\">openapi.json</a>";
    for (label, url) in extra_nav {
        let _ = write!(nav, "<a href=\"{url}\">{}</a>", escape(label));
    }
    let source = match page.source {
        Some(path) => format!("<a href=\"{REPO}/blob/master/{path}\">{path}</a>"),
        None => "the code".to_string(),
    };
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title} · {name}</title><style>{STYLE}</style></head>\
         <body><nav>{nav}</nav><main>{body}</main><footer>{name} {version}. Generated from {source}. \
         <a href=\"{slug}.md\">Markdown</a></footer></body></html>\n",
        title = escape(&page.title),
        name = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
        slug = page.slug,
    )
}

fn respond(content_type: &'static str, body: String) -> Response {
    let mut response = body.into_response();
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// `GET /llms.txt`
pub async fn llms() -> Response {
    respond("text/plain; charset=utf-8", llms_txt())
}

/// `GET /docs`: relative links need the trailing slash.
pub async fn docs_root() -> Redirect {
    Redirect::permanent("/docs/")
}

/// `GET /docs/`
pub async fn docs_index() -> Response {
    page_response("index.html")
}

/// `GET /docs/{file}`: `{slug}.html` or `{slug}.md`.
pub async fn docs_page(extract::Path(file): extract::Path<String>) -> Response {
    page_response(&file)
}

fn page_response(file: &str) -> Response {
    let pages = pages();
    let found = file
        .rsplit_once('.')
        .and_then(|(slug, ext)| Some((pages.iter().find(|p| p.slug == slug)?, ext)));
    match found {
        Some((page, "html")) => respond("text/html; charset=utf-8", page_html(page, &pages, &[])),
        Some((page, "md")) => respond("text/markdown; charset=utf-8", page.markdown.clone()),
        _ => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// Writes the docs site to `dir`: `llms.txt`, `openapi.json`, `index.html` (redirects to
/// `docs/`) and `docs/{slug}.html` and `.md` for every page. `extra_nav` links are added to every
/// page, for docs that only the site has.
pub fn write_site(dir: &Path, extra_nav: &[(&str, &str)]) -> std::io::Result<()> {
    let docs = dir.join("docs");
    std::fs::create_dir_all(&docs)?;
    std::fs::write(dir.join("llms.txt"), llms_txt())?;
    let openapi =
        serde_json::to_string_pretty(&super::openapi::document()).map_err(std::io::Error::other)?;
    std::fs::write(dir.join("openapi.json"), openapi)?;
    std::fs::write(
        dir.join("index.html"),
        "<!doctype html><meta http-equiv=\"refresh\" content=\"0; url=docs/\"><a href=\"docs/\">docs</a>\n",
    )?;
    let pages = pages();
    for page in &pages {
        std::fs::write(
            docs.join(format!("{}.html", page.slug)),
            page_html(page, &pages, extra_nav),
        )?;
        std::fs::write(docs.join(format!("{}.md", page.slug)), &page.markdown)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_unique() {
        let pages = pages();
        let mut slugs: Vec<&str> = pages.iter().map(|p| p.slug.as_str()).collect();
        slugs.sort_unstable();
        slugs.dedup();
        assert_eq!(slugs.len(), pages.len(), "{slugs:?}");
        assert!(slugs.contains(&"index") && slugs.contains(&"weather-python"));
    }

    #[test]
    fn llms_txt_lists_every_route_and_tool() {
        let text = llms_txt();
        for r in routes() {
            assert!(
                text.contains(&format!("`{} {}`", r.method, r.path)),
                "{}",
                r.path
            );
        }
        assert!(!text.contains("`: \n"), "a route has no summary:\n{text}");
        let tools = tools();
        assert!(!tools.is_empty());
        for tool in tools {
            assert!(text.contains(tool["name"].as_str().unwrap()));
        }
    }

    #[test]
    fn first_paragraph_joins_wrapped_lines() {
        assert_eq!(
            first_paragraph("stale-while-\nrevalidate. Then\nmore.\n\nNext"),
            "stale-while-revalidate. Then more."
        );
    }

    #[test]
    fn links_point_at_pages_or_github() {
        assert_eq!(
            rewrite("README.md", "docs/caching.md#top", false),
            "caching.html#top"
        );
        assert_eq!(
            rewrite("docs/architecture-spec.md", "caching.md", false),
            "caching.html"
        );
        assert_eq!(
            rewrite("README.md", "https://example.com", false),
            "https://example.com"
        );
        assert_eq!(
            rewrite("docs/ims-website-api.md", "third-party/x.txt", false),
            format!("{REPO}/blob/master/docs/third-party/x.txt")
        );
        assert!(rewrite("README.md", "./img.png", true).ends_with("/master/img.png"));
    }

    #[test]
    fn site_has_every_page() {
        let dir = std::env::temp_dir().join(format!("weather-docs-{}", std::process::id()));
        write_site(&dir, &[]).unwrap();
        for file in [
            "llms.txt",
            "openapi.json",
            "index.html",
            "docs/index.html",
            "docs/api.md",
        ] {
            assert!(dir.join(file).exists(), "{file}");
        }
        let index = std::fs::read_to_string(dir.join("docs/index.html")).unwrap();
        assert!(index.contains("href=\"python-bindings.html\""));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
