//! Routing — the port of `handleAtlas`. A single fallback handler matches on the path (exact, like the TS),
//! so unknown paths 404 and non-GET/HEAD 405.

use crate::config::Config;
use crate::descriptor::build_descriptor;
use crate::http::{serve, Servable};
use crate::manifest::manifest_json;
use crate::titles;
use crate::util::{fnv1a, json_response, unavailable_response, RELOAD_WAIT};
use crate::AppState;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use std::sync::Arc;
use std::time::Instant;

mod airing;
mod catalog;
mod embed;
mod health;
mod index;
mod index_post;
mod playground;
mod query;
mod recommend;
#[cfg(test)]
mod tests;

use airing::*;
use catalog::*;
use embed::*;
use health::*;
use index::*;
use index_post::*;
use playground::*;
use query::*;
use recommend::*;

pub(crate) use airing::valid_imdb;
pub(crate) use health::{health_state, loses_a_feature, note_catalog_health};
#[cfg(test)]
pub(crate) use index::similar_json;
pub(crate) use index::{
    FACET_LIMIT, MAX_NEIGHBOUR_K, MAX_ROW_PAGE, MAX_SEEDS, MAX_TITLES, NEIGHBOUR_K, ROW_PAGE, SEMANTIC_K,
    SIMILAR_PAGE,
};
pub(crate) use index_post::suggest_pool_mixed;

fn overloaded(class: crate::admission::Class) -> Response {
    let detail = match class {
        crate::admission::Class::Cpu => "Atlas is busy ranking; retry shortly",
        crate::admission::Class::Body => "Atlas is busy reading request bodies; retry shortly",
    };
    unavailable_response(
        serde_json::json!({ "error": "overloaded", "class": class.name(), "detail": detail }).to_string(),
        crate::admission::RETRY_AFTER,
    )
}

#[derive(Debug)]
enum BodyRead {
    Busy,
    TooLarge,
    TimedOut,
}

/// A body slot cannot be held forever by a producer that stops mid-upload. This is a total deadline rather than
/// a per-chunk timer, so a trickle cannot reset it indefinitely; even the largest accepted body has ample time at
/// roughly 2.2 Mbit/s.
const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Aggregate one POST only after entering the body-work class. `Content-Length` lets an oversized request fail
/// without consuming a slot; the streamed cap remains authoritative for chunked or dishonest requests.
async fn body_bytes_held(
    state: &AppState,
    req: Request,
    limit: usize,
) -> Result<(Bytes, crate::admission::Permit), BodyRead> {
    if req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > limit as u64)
    {
        return Err(BodyRead::TooLarge);
    }
    let permit = state.admission.body().await.map_err(|_| BodyRead::Busy)?;
    let body = tokio::time::timeout(BODY_READ_TIMEOUT, axum::body::to_bytes(req.into_body(), limit))
        .await
        .map_err(|_| BodyRead::TimedOut)?
        .map_err(|_| BodyRead::TooLarge)?;
    Ok((body, permit))
}

#[cfg(test)]
async fn body_bytes(state: &AppState, req: Request, limit: usize) -> Result<Bytes, BodyRead> {
    let (body, permit) = body_bytes_held(state, req, limit).await?;
    drop(permit);
    Ok(body)
}

fn body_error(error: BodyRead, too_large: impl FnOnce() -> Response) -> Response {
    match error {
        BodyRead::Busy => overloaded(crate::admission::Class::Body),
        BodyRead::TooLarge => too_large(),
        BodyRead::TimedOut => json_response(
            r#"{"error":"body_timeout","detail":"The request body did not finish within 30 seconds"}"#,
            StatusCode::REQUEST_TIMEOUT,
        ),
    }
}

/// The /configure page, embedded so the binary is self-contained. Region + provider choice is plaintext
/// (no secrets to seal); the page's JS builds the `<region>_<codes>` install URL client-side.
const CONFIGURE_PAGE: &str = include_str!("configure.html");

/// Says why an answer is not the normal one, using /health's reason slugs; absent on a normal answer.
/// The Den app reads it the same way from every addon, so a stale row can be flagged on the row itself
/// instead of the app having to poll /health and guess which rows that affects.
const DEGRADED: &str = "x-den-degraded";
/// The canonical policy that shaped a restricted answer. A relay or shared cache must not be able to hand a Kid
/// an unrestricted (or differently restricted) representation while leaving the JSON looking otherwise valid.
const POLICY: &str = "x-den-policy";

/// A duration in Server-Timing's unit: milliseconds, to a tenth.
fn ms(d: std::time::Duration) -> String {
    format!("{:.1}", d.as_secs_f64() * 1000.0)
}

/// Attach `Server-Timing` — how long each phase of this answer took, readable in browser devtools
/// and by the app. Phase names and durations only; nothing about what was asked.
fn with_timing(mut resp: Response, timing: &str) -> Response {
    if let Ok(v) = header::HeaderValue::from_str(timing) {
        resp.headers_mut().insert("server-timing", v);
    }
    resp
}

/// The `Cache-Tag` on every answer a shared cache may keep.
const CACHE_TAG: &str = "atlas";

/// How long an answer built from the dataset alone is kept: five minutes in a browser, and a month in a shared
/// cache, which den purges by `CACHE_TAG` whenever atlas or its dataset changes (`den-cloudflare-purge`). An
/// answer that is still good is served at once while it is asked again, for a day after it goes stale.
const DATASET_ANSWER: &str = "public, max-age=300, s-maxage=2592000, stale-while-revalidate=86400";

/// An answer that consulted runtime maturity providers, which change without a dataset publish and so without the
/// purge (`runtime_provider_cache_control`).
const RUNTIME_PROVIDER_ANSWER: &str = "public, max-age=300, s-maxage=300, stale-while-revalidate=300";

/// How long past its shared lifetime Cloudflare may hand out its copy of an answer while atlas cannot answer (a 5xx,
/// the box or its uplink down). Only an answer atlas gave is repeated, and while it is down it cannot give a newer
/// one; the alternative is Cloudflare's error page. A week covers an outage over a weekend away.
const STALE_IF_ERROR: u64 = 604_800;

/// The `CDN-Cache-Control` of a public answer whose shared lifetime is its `s-maxage`, so a shared cache may serve it
/// stale on an error. `s-maxage` forbids exactly that in `Cache-Control` (RFC 9111 §5.2.2.10, and Cloudflare ignores
/// `stale-if-error` beside it), and Cloudflare reads `CDN-Cache-Control` in its place, leaving the browser's
/// `Cache-Control` as it is. None for any other answer, and for one shaped by runtime providers: a Kid's restricted
/// answer stays no older than its five minutes, outage or not.
fn edge_policy(cache_control: &str) -> Option<String> {
    if cache_control == RUNTIME_PROVIDER_ANSWER || !cache_control.starts_with("public") {
        return None;
    }
    let directive = |name: &str| {
        cache_control.split(',').map(str::trim).find_map(|d| d.strip_prefix(name)?.strip_prefix('='))
    };
    let max_age = directive("s-maxage")?;
    Some(match directive("stale-while-revalidate") {
        Some(stale) => {
            format!("max-age={max_age}, stale-while-revalidate={stale}, stale-if-error={STALE_IF_ERROR}")
        }
        None => format!("max-age={max_age}, stale-if-error={STALE_IF_ERROR}"),
    })
}

/// Every response leaves through here, so every one carries `Access-Control-Allow-Origin: *` — the
/// 404, a refused /metrics, a 304 and an /embed error included. Setting it per helper left out
/// whatever was built outside those helpers (the /metrics body was), and a browser reports a missing
/// header as a CORS failure rather than the status the server actually sent. The data is public and
/// credential-free, so a wildcard origin gives nothing away.
///
/// It is also where the opt-in request log is written. What the line needs is captured before routing
/// consumes the request, and only when logging is on — off, the whole cost is one bool check.
pub async fn handle(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let log = state.log_requests.then(|| {
        (std::time::Instant::now(), req.method().clone(), loggable_path(req.uri()), request_id(req.headers()))
    });
    let exempt = crate::tos::exempt(&split_config(req.uri().path()).1);
    let mut resp = crate::tos::guard_response(route(State(state), req).await, exempt).await;
    resp.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, header::HeaderValue::from_static("*"));
    resp.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    // The debug headers readable too: a cross-origin fetch sees only the CORS-safelisted headers unless
    // Expose-Headers names more, and Resource Timing hides Server-Timing without Timing-Allow-Origin.
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        // Retry-After and ETag too, or a browser can neither wait as asked nor revalidate.
        header::HeaderValue::from_static("Server-Timing, X-Den-Degraded, X-Den-Policy, Retry-After, ETag"),
    );
    resp.headers_mut().insert("timing-allow-origin", header::HeaderValue::from_static("*"));
    // What a shared cache may keep is named, so the deploy that changes it can drop it by name: den's
    // `den-cloudflare-purge atlas` runs after every atlas release and every new dataset. Cloudflare reads
    // the header and removes it before a browser sees the answer.
    let policy = resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok());
    let edge = policy.and_then(edge_policy).and_then(|edge| header::HeaderValue::from_str(&edge).ok());
    if policy.is_some_and(|cc| cc.starts_with("public")) {
        resp.headers_mut().insert("cache-tag", header::HeaderValue::from_static(CACHE_TAG));
    }
    if let Some(edge) = edge {
        resp.headers_mut().insert("cdn-cache-control", edge);
    }
    if let Some((started, method, path, rid)) = log {
        let degraded = resp.headers().get(DEGRADED).and_then(|v| v.to_str().ok());
        eprintln!(
            "{}",
            request_line(
                &method,
                &path,
                resp.status().as_u16(),
                started.elapsed().as_millis(),
                rid.as_deref(),
                degraded
            )
        );
    }
    resp
}

/// `<METHOD> <path> <status> <ms>ms`, plus ` rid=<id>` when the caller sent an `X-Request-Id` and
/// ` degraded=<reason>` when the answer carries `x-den-degraded` — the same reason `/health` and
/// `/ready` report, but on the one request it actually affected, so "why was this slow/empty"
/// doesn't need a separate `/health` poll timed against the request.
fn request_line(
    method: &Method,
    path: &str,
    status: u16,
    ms: u128,
    rid: Option<&str>,
    degraded: Option<&str>,
) -> String {
    let mut line = format!("{method} {path} {status} {ms}ms");
    if let Some(rid) = rid {
        line.push_str(" rid=");
        line.push_str(rid);
    }
    if let Some(reason) = degraded {
        line.push_str(" degraded=");
        line.push_str(reason);
    }
    line
}

/// The caller's `X-Request-Id`, as a log line may carry it. The Den app sends one per addon request and
/// logs the same id, so a line on each side of a failure can be matched exactly instead of by timestamp.
/// It comes off the network, so only `[A-Za-z0-9_-]` survives and at most 32 of those: nothing in it can
/// break the line apart or forge a second one. Nothing left means no id.
fn request_id(headers: &axum::http::HeaderMap) -> Option<String> {
    let raw = headers.get("x-request-id")?.to_str().ok()?;
    let id: String =
        raw.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(32).collect();
    (!id.is_empty()).then_some(id)
}

/// The request path as the log may show it. A leading per-install config segment becomes `<config>`
/// — it is a user's region and service choice, which a log has no need to keep. Redacted by the same
/// `Config::parse` the router uses, so exactly the segments treated as a config are the ones hidden. A
/// search catalog's query is what someone typed, so it becomes `<query>`. Of the query string only
/// `LOGGED_PARAMS` are kept: they decide what a profile is shown, which is what a log is read for when
/// a Kid sees the wrong titles. Every other parameter is dropped unread.
fn loggable_path(uri: &axum::http::Uri) -> String {
    let path = loggable_route(uri.path());
    let kept: Vec<String> = uri
        .query()
        .unwrap_or("")
        .split('&')
        .filter_map(|kv| {
            let (key, value) = kv.split_once('=').unwrap_or((kv, ""));
            LOGGED_PARAMS.contains(&key).then(|| format!("{key}={}", log_safe(value)))
        })
        .collect();
    if kept.is_empty() {
        path
    } else {
        format!("{path}?{}", kept.join("&"))
    }
}

/// Query parameters a request line shows: the profile policy and paging, none of which carries
/// anything a person typed.
const LOGGED_PARAMS: &[&str] = &["maximumAge", "unknownRatings", "kidAudience", "region", "skip", "limit"];

/// A query value as a log line may carry it. It comes off the network, so only `[A-Za-z0-9_-]`
/// survives and at most 16 of those: nothing in it can break the line apart or forge a second one.
fn log_safe(value: &str) -> String {
    value.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(16).collect()
}

fn loggable_route(path: &str) -> String {
    let trimmed = path.trim_start_matches('/');
    let (first, rest) = trimmed.split_once('/').map_or((trimmed, None), |(f, r)| (f, Some(r)));
    let shown = if Config::parse(first).is_none() {
        path.to_owned()
    } else {
        match rest {
            Some(r) => format!("/<config>/{r}"),
            None => "/<config>".to_owned(),
        }
    };
    redact_search(shown)
}

/// Replace the value of a `search=` path extra with `<query>`; the value ends at `&`, `/` or `.json`.
fn redact_search(path: String) -> String {
    let Some(start) = path.find("search=").map(|i| i + "search=".len()) else { return path };
    let tail = &path[start..];
    let len =
        tail.find(['&', '/']).unwrap_or_else(|| tail.strip_suffix(".json").map_or(tail.len(), str::len));
    format!("{}<query>{}", &path[..start], &tail[len..])
}

// There is deliberately NO server-side request deadline, and this is the third and last thing tried
// here. A 20s one shipped and was measured strictly worse than nothing at the load it was added for.
//
// The catalog path takes two permits in sequence (the country's package list, then the chart), and
// `Semaphore` is FIFO-fair, so every request's SECOND acquire queues behind every other request's
// first. Completions therefore cluster at the very end of the drain rather than spreading across
// it, and truncating that queue does not shed a proportional slice — it discards nearly all of the
// work. Measured at 600 concurrent cold keys: with the deadline, 0 of 600 rows served and 0 keys
// cached, having spent ~579 upstream calls (65 aborted mid-flight); without it, 600 of 600 served
// and cached, in exactly the minimum 1200 calls, p50 34s. Nothing caching also meant the next wave
// was equally cold, so the failure was self-sustaining rather than a spike.
//
// What a deadline actually protects against was already handled: hyper drops the handler future
// when the client disconnects, which releases the permit and the single-flight gate. So a client
// that has given up already stops holding a slot; the queue's length costs latency, which the
// client bounds itself, not resources. Slow-and-correct beats fast-and-empty here — and a 5xx would
// also bypass the serve-stale path that `handle_catalog` promises never returns one.
async fn route(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    // A leading `<region>_<codes>` path segment is a per-install config (Stremio config-URL pattern);
    // strip it and route on the remainder. Absent/garbled → the operator-default config. The dataset,
    // health, and blob routes are config-independent — the config only shapes manifest + catalog.
    let (config, route) = split_config(&path);
    let route = route.as_str();

    if route == "/metrics" {
        return metrics_response(&state, &req);
    }
    // CORS preflight for browser-based Stremio clients (public, credential-free data). The operational metrics
    // endpoint has the narrower authenticated GET/HEAD contract handled above.
    if method == Method::OPTIONS {
        return Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, POST, OPTIONS")
            .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "*")
            // Let browsers cache the preflight for a day so they stop re-preflighting every request.
            .header(header::ACCESS_CONTROL_MAX_AGE, "86400")
            .body(Body::empty())
            .unwrap();
    }

    // Search query-embed proxy: POST /embed forwards the query to den-embed (the single quantizer authority)
    // and returns its int8 vector. Handled before the GET/HEAD guard because it's the one write route.
    if method == Method::POST {
        return if route == "/embed" {
            handle_embed(&state, req).await
        } else if let Some(rest) = route.strip_prefix("/index/") {
            handle_index_post(&state, rest, req).await
        } else if route == "/recommend" {
            handle_recommend(&state, config, req).await
        } else if route == "/playground/import.json" {
            handle_playground_import(&state, req).await
        } else if route == "/airing" {
            handle_airing_batch(&state, req).await
        } else {
            json_response(r#"{"error":"method_not_allowed"}"#, StatusCode::METHOD_NOT_ALLOWED)
        };
    }
    if method != Method::GET && method != Method::HEAD {
        return json_response(r#"{"error":"method_not_allowed"}"#, StatusCode::METHOD_NOT_ALLOWED);
    }
    let headers = req.headers().clone();
    let query = req.uri().query().unwrap_or("").to_owned();
    let ds = state.dataset.as_ref();

    if let Some(scope) = route.strip_prefix("/recommend/").and_then(|rest| rest.strip_suffix(".json")) {
        return handle_recommend_get(&method, &headers, &state, config, scope, &query).await;
    }
    if route == "/" || route == "/configure" || route == "/configure/" {
        return serve_html(&method, &headers, CONFIGURE_PAGE).await;
    }
    if route == "/health" {
        note_health(&state);
        // Standard Den addon health shape (ADDON-02): 200 for liveness, but report `degraded` so the
        // app's Plugins screen (and any monitor) can see a problem.
        return json_response(state_health_body(&state), StatusCode::OK);
    }
    // `/ready` — the alertable one. `/health` answers 200 whatever is wrong, by the addon convention
    // (ADDON-02), which is right for a liveness probe and useless for waking someone. This returns 503 when a
    // feature class is off, so a plain `curl -f`, a systemd timer or an uptime check is enough to notice —
    // no scraper, no rules file. Cosmetic degradation still answers 200: a monitor that cries wolf over a
    // stale catalog is a monitor that gets muted before the outage it was meant to catch.
    if route == "/ready" {
        note_health(&state);
        let now = state_health(&state);
        let serious = now.is_some_and(|(reason, _)| loses_a_feature(reason));
        let body = state_health_body(&state);
        let status = if serious { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK };
        return json_response(body, status);
    }
    if route == "/manifest.json" {
        // The labels' vocabularies come from the indexes if they are in memory (they load as atlas starts); a
        // manifest asked before that offers none of them and is cached for a minute, not an hour.
        let loaded = state.index.as_ref().and_then(|queries| queries.loaded());
        let taxonomy = state
            .index
            .is_some()
            .then(|| loaded.as_deref().map_or(&crate::stremio::UNLOADED, |indexes| indexes.taxonomy()));
        let cache_control = if taxonomy.is_some_and(|taxonomy| !taxonomy.is_loaded()) {
            "public, max-age=60"
        } else {
            "public, max-age=3600, stale-while-revalidate=600, stale-if-error=86400"
        };
        return serve_json(
            &method,
            &headers,
            manifest_json(
                &config,
                state.titles.is_some(),
                state.motn.enabled(),
                state.tvmaze.enabled(),
                taxonomy,
                state.tmdb_proxy || state.catalog.asks_tmdb(),
                state.catalog.asks_justwatch(),
            ),
            cache_control,
            None,
        )
        .await;
    }
    if route == "/dataset.json" {
        return match ds {
            Some(ds) => {
                // No Last-Modified. The dataset's date is not this body's date: the embed/index flags
                // change the body under the same date, so a client revalidating with If-Modified-Since
                // alone would be told a changed descriptor had not changed. The ETag covers every byte.
                serve_json(
                    &method,
                    &headers,
                    build_descriptor(ds, state.embed.is_some(), state.index.is_some()),
                    "public, max-age=300, stale-while-revalidate=3600, stale-if-error=86400",
                    None,
                )
                .await
            }
            None => unavailable_response(
                r#"{"error":"dataset_unavailable","detail":"the dataset failed to load (missing/old dataset.meta.json); refresh it with scripts/fetch-dataset.sh"}"#,
                RELOAD_WAIT,
            ),
        };
    }
    if let Some(rest) = route.strip_prefix("/catalog/") {
        return handle_catalog(&method, &headers, rest, &query, &config, &state).await;
    }
    if let Some(rest) = route.strip_prefix("/meta/") {
        return handle_meta(&method, &headers, rest, &state).await;
    }
    if let Some(rest) = route.strip_prefix("/index/") {
        return handle_index(&method, &headers, rest, &query, &state).await;
    }
    if let Some(id) = route.strip_prefix("/airing/tv/") {
        return handle_airing(&method, &headers, &state, id, &query).await;
    }
    if route == "/playground" || route.starts_with("/playground/") {
        return handle_playground(&method, &headers, route, &query, &state).await;
    }
    json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND)
}

fn metrics_response(state: &AppState, req: &Request) -> Response {
    if !crate::metrics::authorized(req.headers(), state.metrics_token.as_deref()) {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    }
    match *req.method() {
        Method::GET => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(crate::metrics::render(state)))
            .unwrap(),
        Method::HEAD => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap(),
        _ => {
            let mut response =
                json_response(r#"{"error":"method_not_allowed"}"#, StatusCode::METHOD_NOT_ALLOWED);
            response.headers_mut().insert(header::ALLOW, "GET, HEAD".parse().unwrap());
            response
        }
    }
}

/// The embedded landing/configure page — served through the conditional layer so it gets a strong ETag
/// + `If-None-Match`/304 for free, plus a modest TTL (the page changes only on redeploy).
async fn serve_html(method: &Method, headers: &axum::http::HeaderMap, html: &'static str) -> Response {
    serve(
        method,
        headers,
        Servable {
            etag_base: fnv1a(html),
            content_type: "text/html; charset=utf-8".to_owned(),
            cache_control: "public, max-age=3600, stale-while-revalidate=600".to_owned(),
            last_modified: None,
            accept_ranges: true,
            body: Bytes::from_static(html.as_bytes()),
        },
    )
    .await
}

/// A JSON answer, always whole: a `Range` is ignored (RFC 9110 lets a server answer it with a 200), because the
/// prose guard can only judge a whole body and refuses a slice of one (`tos::guard_response`).
async fn serve_json(
    method: &Method,
    headers: &axum::http::HeaderMap,
    body: String,
    cache_control: &str,
    last_modified: Option<String>,
) -> Response {
    serve_json_with_identity(method, headers, body, cache_control, last_modified, None).await
}

/// A JSON answer whose ETag is scoped by canonical request identity as well as response bytes. This matters
/// even when two policies happen to produce the same page today: a validator learned under one Kid policy or
/// explicit region must never validate another policy's response after the underlying mapping grows.
async fn serve_json_for_policy(
    method: &Method,
    headers: &axum::http::HeaderMap,
    body: String,
    cache_control: &str,
    last_modified: Option<String>,
    maturity: crate::maturity::Policy,
    runtime_provider_applies: bool,
) -> Response {
    let identity = maturity.cache_identity();
    // Runtime providers can change without a dataset publish (and therefore without the release cache purge).
    // Only answers whose body consulted them get a short TTL. Their observations are public, so ordinary answers
    // remain shareable; a taste-bearing URL that was already private stays private.
    let cache_control = runtime_provider_cache_control(cache_control, runtime_provider_applies);
    let mut response =
        serve_json_with_identity(method, headers, body, cache_control, last_modified, identity.as_deref())
            .await;
    if let Some(identity) = identity.and_then(|value| header::HeaderValue::from_str(&value).ok()) {
        response.headers_mut().insert(POLICY, identity);
    }
    response
}

fn runtime_provider_cache_control(cache_control: &str, runtime_provider_applies: bool) -> &str {
    if runtime_provider_applies {
        if cache_control.starts_with("private") {
            "private, max-age=300"
        } else {
            RUNTIME_PROVIDER_ANSWER
        }
    } else {
        cache_control
    }
}

async fn serve_json_with_identity(
    method: &Method,
    headers: &axum::http::HeaderMap,
    body: String,
    cache_control: &str,
    last_modified: Option<String>,
    identity: Option<&str>,
) -> Response {
    let etag_base = identity.map_or_else(|| fnv1a(&body), |identity| fnv1a(&format!("{identity}\n{body}")));
    serve(
        method,
        headers,
        Servable {
            etag_base,
            content_type: "application/json".to_owned(),
            cache_control: cache_control.to_owned(),
            last_modified,
            accept_ranges: false,
            body: Bytes::from(body.into_bytes()),
        },
    )
    .await
}

/// First value of `key` in a `k=v&k2=v2` query string (the datasetVersion is hex, so no percent-decoding).
pub(crate) fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let mut it = kv.splitn(2, '=');
        (it.next()? == key).then(|| it.next().unwrap_or("").to_owned())
    })
}

/// Split an optional leading `<region>_<codes>` config segment off the path — returning the parsed
/// config (or the operator default) and the remaining route with a leading `/`.
fn split_config(path: &str) -> (Config, String) {
    let trimmed = path.trim_start_matches('/');
    let mut it = trimmed.splitn(2, '/');
    let first = it.next().unwrap_or("");
    if let Some(cfg) = Config::parse(first) {
        (cfg, format!("/{}", it.next().unwrap_or("")))
    } else {
        (Config::default_config(), path.to_owned())
    }
}

/// First non-empty value of `key` in a Stremio path-extra like `country=SE&genre=Action`.
fn extra_value(extra: &str, key: &str) -> Option<String> {
    extra.split('&').find_map(|kv| {
        let mut it = kv.splitn(2, '=');
        (it.next()? == key).then(|| it.next().unwrap_or("").to_owned()).filter(|v| !v.is_empty())
    })
}

/// Decode `%XX` escapes in a path-extra value (a search query arrives encoded); a malformed escape is
/// kept as written.
pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high << 4) | low);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
