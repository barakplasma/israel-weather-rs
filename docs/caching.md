# Caching and IMS protection

Two layers keep the server from hammering IMS, and two layers keep clients fast.

```mermaid
flowchart LR
    B["Browser"] -->|"short max-age, v=fetched_at in URL"| CF["Cloudflare edge"]
    CF -->|"miss or stale, request-collapsed"| S["weather server"]
    S -->|"refresh(): 5 min floor, backoff on failure, one at a time"| I["IMS"]
    S -->|"native routes: per-endpoint TTL, one lock, retry delay"| I
    CF -. "origin errors: serve stale up to 1 day" .-> B
```

## What protects IMS (server side, cannot be bypassed by config)

| Path | Limit |
|---|---|
| Bulk refresh (XML and 4 JSON feeds), from cron or a page load | At most one download per 5 minutes (`MIN_UPSTREAM_INTERVAL`), enforced inside `refresh()`. If any source fails, the wait doubles: 10, 20, 40, then 60 minutes, and resets after a clean run. Only one refresh runs at a time. |
| Page load (`POST /api/refresh`) | Starts a refresh only if the last attempt is older than `--max-age-minutes` **and** the floor or backoff allows it. Spam from clients cannot raise IMS traffic. |
| Native `/{lang}/…` routes and current analysis | Per-endpoint cache time (5 min, 1 h or 24 h), a single lock for all fetches, and a retry delay after a failed fetch. |
| Offline mode | No IMS calls at all. |

`--max-age-minutes` only decides when a page asks for a refresh; the floor decides whether IMS is actually called. Cloudflare adds a third layer: identical requests are collapsed into one origin request.

## Headers the server sends

Public responses carry two headers:

- `Cache-Control: public, max-age=<short>` for browsers.
- `CDN-Cache-Control: max-age=<N>, stale-while-revalidate=<M>, stale-if-error=<D>` for the edge (RFC 9213). Cloudflare gives `CDN-Cache-Control` precedence over `Cache-Control`.

`s-maxage` and `must-revalidate` are deliberately not used: Cloudflare treats both as `proxy-revalidate`, which switches off stale-while-revalidate and stale-if-error.

| Route | Browser | Edge fresh | Edge serves stale while refetching | Edge serves stale on origin 5xx |
|---|---|---|---|---|
| `/v1/forecast` | 60 s | 5 min | 5 min | 1 day |
| `/api/ims`, `/{lang}/warnings`, `/{lang}/now_analysis/*` | 30 s | 1 min | 4 min | 1 day |
| `/{lang}/full_forecast_data/*` | 60 s | 15 min | 15 min | 1 day |
| `/{lang}/radar_satellite` | 60 s | 5 min | 5 min | 1 day |
| `/v1/search`, IMS dictionaries | 1 h | 1 day | 1 day | 7 days |
| `/openapi.json` | 5 min | 1 h | 1 h | 1 day |
| Errors, stale IMS data, `/api/*` other than `ims`, `/healthz`, unknown | `no-store` | not cached | | |
| Hashed web assets | 1 year, `immutable` | | | |
| `index.html`, `sw.js`, manifest | `no-cache` | | | |

The web UI appends `v=<fetched_at>` to its `/v1/forecast` and `/api/ims` requests. When the server publishes new data the URL changes, so a browser or CDN copy of the old version is never reused, and the page reloads by itself.

## Cloudflare setup

Cloudflare caches by file extension and **does not cache JSON or HTML by default**, so without a rule none of the API responses above are cached.

1. **Cache Rule** (Caching → Cache Rules), name `weather api`:
   - When: `(http.host eq "YOUR.HOSTNAME") and (starts_with(http.request.uri.path, "/v1/") or http.request.uri.path eq "/api/ims" or http.request.uri.path eq "/openapi.json" or starts_with(http.request.uri.path, "/en/") or starts_with(http.request.uri.path, "/he/"))`
   - Then: Cache eligibility **Eligible for cache**; Edge TTL **Use cache-control header if present, bypass cache if not**; Browser TTL **Respect origin**. Leave the cache key at its default (query string included, so `v` works).
2. **Browser Cache TTL** (Caching → Configuration): set to **Respect Existing Headers**. Cloudflare otherwise uses the higher of its own browser TTL and `max-age`, which would override the short browser lifetimes above.
3. **Tiered Cache**: enable Smart Tiered Cache, so a miss at one edge location is served from an upper tier instead of reaching the server.
4. Do not add `/api/status`, `/api/refresh` or `/healthz` to the rule. `POST` is never cached, and the others are `no-store`.

Check with `curl -sI 'https://YOUR.HOSTNAME/v1/forecast?latitude=32.08&longitude=34.78'` twice and read `cf-cache-status`: `MISS` then `HIT`. `UPDATING` or `STALE` means stale-while-revalidate or stale-if-error is working. `DYNAMIC` means the cache rule is not matching.
