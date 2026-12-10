//! Routing — the port of `handleAtlas`. A single fallback handler matches on the path (exact, like the TS),
//! so unknown paths 404 and non-GET/HEAD 405.

use crate::config::Config;
use crate::descriptor::build_descriptor;
use crate::http::{serve, Servable};
use crate::manifest::manifest_json;
use crate::titles;
use crate::util::{fnv1a, json_response, unavailable_response, RELOAD_WAIT};
use crate::{AppState, EmbedProxy};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use std::sync::Arc;
use std::time::Instant;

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
        return serve_json(
            &method,
            &headers,
            manifest_json(
                &config,
                state.titles.is_some(),
                state.motn.enabled(),
                state.tvmaze.enabled(),
                state.index.is_some(),
                state.tmdb_proxy,
            ),
            "public, max-age=3600, stale-while-revalidate=600, stale-if-error=86400",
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
                    build_descriptor(
                        ds,
                        state.embed.as_ref().is_some_and(EmbedProxy::available),
                        state.index.is_some(),
                    ),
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

/// `GET /airing/tv/<tmdbId>[?imdb=tt…]` — one series' release schedule from TVmaze (`tvmaze.rs`): the same for
/// every household, so it is cached publicly for `tvmaze::max_age` (hours while it can still move, days once it is
/// settled) and revalidated by its ETag. TVmaze is asked by
/// IMDb id: the dataset's own for the TMDB id, else the `imdb` hint. A hint never replaces the dataset's id, and
/// the answer is kept by IMDb id, so a wrong hint can only shape the answer at its own URL.
///
/// A series atlas has never looked up waits briefly (`tvmaze::FIRST_WAIT`) for the background pass. Still pending
/// after that, it is a `404` with `"pending": true` that no cache keeps; a series TVmaze has no show for is a
/// cacheable `404`.
async fn handle_airing(
    method: &Method,
    headers: &axum::http::HeaderMap,
    state: &Arc<AppState>,
    id: &str,
    query: &str,
) -> Response {
    let cached = format!("public, max-age={}", crate::tvmaze::MAX_AGE);
    let not_found = |body: &'static str, cache_control: &str| {
        let mut resp = json_response(body, StatusCode::NOT_FOUND);
        if let Ok(value) = header::HeaderValue::from_str(cache_control) {
            resp.headers_mut().insert(header::CACHE_CONTROL, value);
        }
        resp
    };
    let tmdb = id.parse::<u32>().ok().filter(|id| *id > 0);
    let (true, Some(tmdb)) = (state.tvmaze.enabled(), tmdb) else {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    };
    let hint = query_param(query, "imdb").filter(|imdb| valid_imdb(imdb));
    let Some(imdb) = dataset_imdb(state, tmdb).await.or(hint) else {
        return not_found(r#"{"error":"not_found"}"#, &cached);
    };
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    if state.tvmaze.want(&imdb, now) {
        state.tvmaze.settle(&imdb, crate::tvmaze::FIRST_WAIT).await;
    }
    let airing = state.tvmaze.airing(&imdb, now);
    let kept = crate::tvmaze::max_age(&airing, tmdb).map(|seconds| format!("public, max-age={seconds}"));
    match (airing, kept) {
        (crate::tvmaze::Airing::Show(answer), Some(kept)) => {
            serve_json(method, headers, answer.to_string(), &kept, None).await
        }
        (crate::tvmaze::Airing::Unknown, Some(kept)) => not_found(r#"{"error":"not_found"}"#, &kept),
        _ => not_found(r#"{"error":"not_found","pending":true}"#, "no-store"),
    }
}

/// Series one `POST /airing` may name: a household's whole following, the web's content-wire title limit.
const AIRING_BATCH: usize = 512;

/// One series as `POST /airing` names it.
#[derive(serde::Deserialize)]
struct AiringAsk {
    tmdb: u32,
    #[serde(default)]
    imdb: Option<String>,
}

/// `POST /airing` with `{"series":[{"tmdb","imdb"?}…]}` (at most `AIRING_BATCH`) — every followed series' schedule in
/// one round trip, which is how a client sweeps a library: one `GET /airing/tv/<id>` per series cost a household of
/// ~800 followed series ~800 round trips per Home visit, and past den-edge's per-member budget the rest were refused.
/// The answer is the GET's for each series, in the order asked, with the freshness the GET would have sent:
/// `{"airing":[{"tmdb","maxAge","airing"}…]}`, `airing` null where TVmaze has no show, and `{"tmdb","pending":true}`
/// for a first lookup still running after one shared `tvmaze::FIRST_WAIT`. It differs per household, so no cache
/// keeps it (`no-store`); a title page's single series stays the cacheable GET.
async fn handle_airing_batch(state: &Arc<AppState>, req: Request) -> Response {
    if !state.tvmaze.enabled() {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    }
    let bad = || json_response(r#"{"error":"bad_request"}"#, StatusCode::BAD_REQUEST);
    let body = match body_bytes_held(state, req, 64 * 1024).await {
        Ok((body, permit)) => {
            drop(permit);
            body
        }
        Err(error) => return body_error(error, bad),
    };
    #[derive(serde::Deserialize)]
    struct Body {
        series: Vec<AiringAsk>,
    }
    let Ok(Body { series }) = serde_json::from_slice::<Body>(&body) else { return bad() };
    if series.len() > AIRING_BATCH {
        return bad();
    }
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let mut asked: Vec<(u32, Option<String>)> = Vec::with_capacity(series.len());
    let mut seen = std::collections::HashSet::new();
    for one in series.into_iter().filter(|one| one.tmdb > 0) {
        if !seen.insert(one.tmdb) {
            continue;
        }
        let hint = one.imdb.filter(|imdb| valid_imdb(imdb));
        asked.push((one.tmdb, dataset_imdb(state, one.tmdb).await.or(hint)));
    }
    let named: Vec<&str> = asked.iter().filter_map(|(_, imdb)| imdb.as_deref()).collect();
    let pending: Vec<&str> = named
        .iter()
        .zip(state.tvmaze.want_batch(named.iter().copied(), now))
        .filter_map(|(imdb, pending)| pending.then_some(*imdb))
        .collect();
    let deadline = std::time::Instant::now() + crate::tvmaze::FIRST_WAIT;
    for imdb in pending {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        state.tvmaze.settle(imdb, left).await;
    }
    let answers: Vec<serde_json::Value> = asked
        .iter()
        .map(|(tmdb, imdb)| {
            let Some(imdb) = imdb else {
                return serde_json::json!({ "tmdb": tmdb, "maxAge": crate::tvmaze::MAX_AGE, "airing": null });
            };
            let airing = state.tvmaze.airing(imdb, now);
            match (crate::tvmaze::max_age(&airing, *tmdb), airing) {
                (Some(max_age), crate::tvmaze::Airing::Show(answer)) => {
                    serde_json::json!({ "tmdb": tmdb, "maxAge": max_age, "airing": answer })
                }
                (Some(max_age), _) => serde_json::json!({ "tmdb": tmdb, "maxAge": max_age, "airing": null }),
                (None, _) => serde_json::json!({ "tmdb": tmdb, "pending": true }),
            }
        })
        .collect();
    json_response(serde_json::json!({ "airing": answers }).to_string(), StatusCode::OK)
}

/// Whether an `imdb` hint names an IMDb title: `tt` and digits, as TVmaze's lookup takes it.
pub(crate) fn valid_imdb(imdb: &str) -> bool {
    imdb.len() <= 12
        && imdb.strip_prefix("tt").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The IMDb id the dataset's facts give a series, once the indexes are loaded; `None` without them.
async fn dataset_imdb(state: &Arc<AppState>, tmdb: u32) -> Option<String> {
    let (indexes, _) = state.index.as_ref()?.get(|| ()).await.ok()?;
    indexes.facts.as_ref()?.get(tmdb, den_index::MediaType::Tv)?.imdb_id.map(str::to_owned)
}

/// `POST /playground/import.json` — a playground file (`playground::FILE_FORMAT`) read back to the state it
/// holds: `{"state", "query", "removed"}`, where `query` is that state as the page's address carries it and
/// `removed` names the knobs an older file had that no longer exist. A 400 names what it refused. Pure JSON:
/// nothing is ranked, so the indexes are not loaded.
async fn handle_playground_import(state: &Arc<AppState>, req: Request) -> Response {
    if !(state.playground && state.index.is_some()) {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    }
    let bad_request = |detail: String| {
        json_response(
            serde_json::json!({ "error": "bad_request", "detail": detail }).to_string(),
            StatusCode::BAD_REQUEST,
        )
    };
    // A full export of twelve seeds at 200 titles each is well under this.
    let (body, _body_permit) = match body_bytes_held(state, req, 8 * 1024 * 1024).await {
        Ok(body) => body,
        Err(error) => return body_error(error, || bad_request("the file is larger than 8 MB".to_owned())),
    };
    let file: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(file) => file,
        Err(e) => return bad_request(format!("not JSON: {e}")),
    };
    match crate::playground::import(&file) {
        Ok((restored, removed)) => json_response(
            serde_json::json!({ "state": restored.to_json(), "query": restored.query(), "removed": removed })
                .to_string(),
            StatusCode::OK,
        ),
        Err(detail) => bad_request(detail),
    }
}

/// `/playground` (the page), `/playground/params.json` (the knobs and production's values),
/// `/playground/similar/{movie|series}/{id}.json?<knob>=…&limit=` (a tuned More Like This),
/// `/playground/rows.json?seeds=…&inspect=…&<knob>=…&limit=&judged=` (the same for up to twelve seeds in one
/// request, with `inspect` naming an arbitrary candidate to explain and `judged=1` adding judged scores) and
/// `/playground/judged.json?<knob>=…` (those knobs scored against the judged set). All 404 unless
/// `PLAYGROUND` and `INDEX_QUERIES` are both on (`playground.rs`). Answers are `no-store`: a tuned row is an
/// experiment, and nothing should keep one where a production row is looked for.
async fn handle_playground(
    method: &Method,
    headers: &axum::http::HeaderMap,
    route: &str,
    query: &str,
    state: &Arc<AppState>,
) -> Response {
    let started = Instant::now();
    let not_found = || json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    let (true, Some(queries)) = (state.playground, state.index.as_ref()) else { return not_found() };
    if route == "/playground" {
        return serve_html(method, headers, crate::playground::PAGE).await;
    }
    if route == "/playground/params.json" {
        return serve_json(method, headers, crate::playground::params_json(), "no-store", None).await;
    }
    if route == "/playground/titles.json" {
        // A 404 without the title index (`TITLE_SEARCH` off, or its first build not landed): the page then
        // searches with `/index/query.json`.
        let Some(export) = state.titles.as_ref().and_then(|t| t.index()) else { return not_found() };
        let (q, _) = crate::playground::take_param(query, "q");
        let q = q.unwrap_or_default();
        let (indexes, _) = match queries.get(|| warm_embed(state)).await {
            Ok(got) => got,
            Err(e) => {
                eprintln!("index load failed: {e}");
                return unavailable_response(r#"{"error":"index_unavailable"}"#, RELOAD_WAIT);
            }
        };
        let body = crate::playground::titles(&indexes, &export, &q).to_string();
        return serve_json(method, headers, body, "no-store", None).await;
    }
    enum Ask {
        Judged,
        Similar(den_index::MediaType, u32),
        Rows { judged: bool },
        Export { full: bool, judged: bool },
    }
    let bad_request = |detail: String| {
        json_response(
            serde_json::json!({ "error": "bad_request", "detail": detail }).to_string(),
            StatusCode::BAD_REQUEST,
        )
    };
    // Only `rows.json` and `export.json` read `seeds` and `suggest`, only `export.json` reads `full`, and only
    // those two read `judged`; everywhere else they are left in the query, where `parse` refuses them.
    let (ask, query) = match route {
        "/playground/judged.json" => (Ask::Judged, query.to_owned()),
        "/playground/rows.json" => {
            // `judged=1` adds the judged set's scores to the answer, so the page's one request per change
            // also carries how the change scores.
            let (judged, rest) = crate::playground::take_param(query, "judged");
            (Ask::Rows { judged: judged.as_deref() == Some("1") }, rest)
        }
        "/playground/export.json" => {
            let (full, rest) = crate::playground::take_param(query, "full");
            let (judged, rest) = crate::playground::take_param(&rest, "judged");
            (Ask::Export { full: full.as_deref() == Some("1"), judged: judged.as_deref() == Some("1") }, rest)
        }
        _ => {
            let Some(rest) = route.strip_prefix("/playground/similar/").and_then(|r| r.strip_suffix(".json"))
            else {
                return not_found();
            };
            let Some((media_type, tmdb_id)) = rest
                .split_once('/')
                .and_then(|(type_, id)| Some((index_media_type(type_)?, id.parse::<u32>().ok()?)))
            else {
                return not_found();
            };
            (Ask::Similar(media_type, tmdb_id), query.to_owned())
        }
    };
    let parsed = match ask {
        Ask::Rows { .. } | Ask::Export { .. } => crate::playground::State::parse(&query),
        _ => crate::playground::parse(&query).map(|tuning| crate::playground::State {
            tuning,
            seeds: Vec::new(),
            suggest: Vec::new(),
            inspect: None,
        }),
    };
    let playground_state = match parsed {
        Ok(parsed) => parsed,
        Err(detail) => return bad_request(detail),
    };
    if let (Ask::Rows { .. }, Err(detail)) =
        (&ask, crate::playground::rows_limit(playground_state.tuning.limit))
    {
        return bad_request(detail);
    }
    let meta = state.dataset.as_ref().map(|ds| ds.meta.clone());
    let titles = state.titles.clone();
    let (indexes, loaded_in) = match queries.get(|| warm_embed(state)).await {
        Ok(got) => got,
        Err(e) => {
            eprintln!("index load failed: {e}");
            return unavailable_response(r#"{"error":"index_unavailable"}"#, RELOAD_WAIT);
        }
    };
    let ranking = Instant::now();
    let answered = state
        .admission
        .cpu(move || {
            let export = titles.as_ref().and_then(|t| t.index());
            let sources = crate::playground::Sources { indexes: &indexes, export: export.as_deref() };
            let s = &playground_state;
            match ask {
                Ask::Similar(media_type, tmdb_id) => {
                    crate::playground::answer(&sources, media_type, tmdb_id, &s.tuning).to_string()
                }
                Ask::Rows { judged } => {
                    let mut answer =
                        crate::playground::rows(&sources, &s.seeds, &s.suggest, s.inspect, &s.tuning);
                    if judged {
                        answer["judged"] = crate::playground::judged(&sources, &s.tuning);
                    }
                    answer.to_string()
                }
                Ask::Judged => crate::playground::judged(&sources, &s.tuning).to_string(),
                Ask::Export { full, judged } => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    let provenance = crate::playground::Provenance {
                        dataset_version: meta.as_ref().map_or("", |m| m.dataset_version.as_str()),
                        store_sha256: meta.as_ref().and_then(|m| m.store_sha256.as_deref()),
                        now,
                    };
                    crate::playground::export(&sources, s, &provenance, full, judged).to_string()
                }
            }
        })
        .await;
    let body = match answered {
        Ok(body) => body,
        Err(crate::admission::RunError::Busy) => return overloaded(crate::admission::Class::Cpu),
        Err(crate::admission::RunError::Failed(e)) => {
            eprintln!("playground answer failed: {e}");
            return json_response(r#"{"error":"index_failed"}"#, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let load = loaded_in.map(|d| format!("load;dur={}, ", ms(d))).unwrap_or_default();
    let resp = serve_json(method, headers, body, "no-store", None).await;
    with_timing(
        resp,
        &format!("{load}rank;dur={}, total;dur={}", ms(ranking.elapsed()), ms(started.elapsed())),
    )
}

/// `POST /embed` — the search query-embed proxy. Forwards the JSON body (`{"text":"…"}`) to den-embed and
/// returns its response verbatim (`{"vector":int8[dims],"dims":Int,"model":String}`). den-atlas never runs
/// the model, so a query embeds through the SAME bge-m3 + int8 quantizer as the corpus (the alignment rule),
/// and den-embed stays internal. Absent `EMBED_URL` ⇒ 503 (dataset serving is unaffected).
async fn handle_embed(state: &Arc<AppState>, req: Request) -> Response {
    let started = Instant::now();
    let Some(proxy) = state.embed.as_ref() else {
        return json_response(
            r#"{"error":"embed_unavailable","detail":"search embeds are not configured (EMBED_URL unset)"}"#,
            StatusCode::SERVICE_UNAVAILABLE,
        );
    };
    // Passed on to den-embed, so its log line for this query carries the same id as the app's and ours.
    let rid = request_id(req.headers());
    // A search query is short — cap the body so this can't relay large payloads to the internal service.
    // Keep the body-class permit until an embed slot belongs to this request. Otherwise a fast producer wave
    // could leave arbitrarily many completed bodies queued in front of the proxy's four permits.
    let (body, body_permit) = match body_bytes_held(state, req, 64 * 1024).await {
        Ok(body) => body,
        Err(error) => {
            return body_error(error, || json_response(r#"{"error":"bad_request"}"#, StatusCode::BAD_REQUEST))
        }
    };
    // Bounded, with a deadline — an unauthenticated public POST must not be able to open as many
    // concurrent model invocations as a client cares to make, and a queue without a deadline is just
    // a slower way of failing.
    let Ok(Ok(_permit)) =
        tokio::time::timeout(crate::EMBED_WAIT, proxy.inflight.clone().acquire_owned()).await
    else {
        // As long again as it just waited for a slot.
        return unavailable_response(
            r#"{"error":"embed_busy","detail":"too many concurrent embeds; retry shortly"}"#,
            crate::EMBED_WAIT,
        );
    };
    drop(body_permit);
    let upstream = Instant::now();
    let resp = match proxy.call("/embed", body, rid.as_deref()).await {
        Ok(resp) => {
            let status = resp.status;
            // den-embed's own wait hint, when it gives one, reaches the client.
            let retry_after = resp.headers.get(header::RETRY_AFTER).cloned();
            let mut out = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/json")
                // A POST proxy of per-query vectors — never let a heuristic/intermediary cache these.
                .header(header::CACHE_CONTROL, "no-store")
                .body(Body::from(resp.body))
                .unwrap();
            if let Some(value) = retry_after {
                out.headers_mut().insert(header::RETRY_AFTER, value);
            }
            out
        }
        Err(e) => {
            crate::util::log_throttled!("embed upstream error: {e}");
            json_response(r#"{"error":"embed_upstream_failed"}"#, StatusCode::BAD_GATEWAY)
        }
    };
    with_timing(resp, &format!("embed;dur={}, total;dur={}", ms(upstream.elapsed()), ms(started.elapsed())))
}

/// Whether a degraded reason means a FEATURE CLASS IS OFF, rather than that the answers are merely older.
///
/// `stale_catalog` serves yesterday's rows: worth knowing, not worth waking anyone. `facts_unusable` and
/// `dataset_unavailable` silently remove whole capabilities — people search, imdbId, countries, /recommend's
/// reading of a title — while every request still answers 200. That is the state that sat unnoticed for
/// nineteen minutes and surfaced as bad search results rather than as a signal, so the two must not look
/// alike to a monitor.
pub(crate) fn loses_a_feature(reason: &str) -> bool {
    matches!(
        reason,
        "dataset_unavailable"
            | "facts_unusable"
            | "store_unusable"
            | "rows_unusable"
            | "votes_unusable"
            | "votes_pending"
            | "embed_unavailable"
    )
}

/// What `/health` reports: `None` when healthy, else the reason slug and a one-sentence detail.
/// Dataset-unavailable outranks a stale catalog (no dataset is the more severe condition): no dataset ⇒
/// `dataset_unavailable`; else a failed last JustWatch refresh ⇒ `stale_catalog`; then a suspected schema break;
/// then a declared facts file the last index load couldn't read ⇒ `facts_unusable`. One function feeds both the
/// body and the state-change log line, so the two cannot disagree.
#[allow(clippy::too_many_arguments)]
pub(crate) fn health_state(
    dataset_loaded: bool,
    catalog_fresh: bool,
    schema_suspect: bool,
    facts_unusable: bool,
    store_unusable: bool,
    rows_unusable: bool,
    votes_unusable: bool,
    votes_pending: bool,
) -> Option<(&'static str, &'static str)> {
    if !dataset_loaded {
        Some(("dataset_unavailable", "dataset failed to load; refresh with scripts/fetch-dataset.sh"))
    } else if !catalog_fresh {
        Some(("stale_catalog", "last JustWatch refresh failed; serving stale catalog"))
    } else if schema_suspect {
        // Ranks below the two above: those mean rows are missing, this means rows are SHORT. It has
        // to be here at all because a partial break is otherwise invisible — a chart that comes back
        // with a fifth of its titles is a successful refresh by every other measure, caches as
        // complete for the full TTL, and serves with an hour of max-age.
        Some((
            "catalog_schema_suspect",
            "a JustWatch chart returned far fewer usable titles than it carried; rows may be short",
        ))
    } else if store_unusable {
        // The store is what More Like This ranks on. Without it the rail silently falls back to the
        // pre-pooled scorer — every request still answers, and answers worse, which is the shape of
        // failure `den-update`'s probe exists to catch and cannot see unless it is named here.
        //
        // "no store" covers both ways it happens, deliberately: a manifest that declares one atlas
        // cannot read, and a manifest that declares none. The detail line is the one sentence an
        // operator gets, and naming only the first would misdescribe the case that actually fires when
        // an atlas that wants a store meets a generation published before stores existed.
        Some((
            "store_unusable",
            "no usable store; More Like This falls back to the pre-pooled scorer (premise index only)",
        ))
    } else if facts_unusable {
        // Everything still answers, from labels and facets alone — which is why it is invisible without this:
        // recommendations lose their dates, people and countries, and search its people and other titles.
        Some(("facts_unusable", "the dataset's facts did not read; /recommend and search run without facts"))
    } else if rows_unusable {
        // The store can read perfectly and its twelve `facet_*` sections still be missing or mis-typed.
        // Every browse row then answers `{"titles":[],"total":0}` — a whole screen blank — with nothing
        // else wrong anywhere, which is why this needed a reason of its own rather than folding into the
        // two above.
        Some(("rows_unusable", "the dataset's facet rows did not read; every browse row is empty"))
    } else if votes_unusable {
        // A row that is FULL and in the wrong order, which is the one failure here that looks like a
        // working addon. Neither vote source has a count — no TMDB counts are kept (`tmdb.rs`) and the
        // store's `votes` column reads nothing — so every browse row falls back to tmdb-id order, which
        // is how *La Job* came to sit beside *Game of Thrones*. It shipped once, silently, because
        // `votes_of` answered 0 for every title and said nothing.
        Some((
            "votes_unusable",
            "no vote counts kept from TMDB or in the store; every browse row falls back to tmdb-id order",
        ))
    } else if votes_pending {
        // The counts are kept but the indexes in memory were built without them (or they are still being
        // read): search and the facet lane rank every title at 0 votes, so country and type searches answer
        // nothing, while the load line said the counts were in.
        Some((
            "votes_pending",
            "TMDB vote counts have not reached the indexes; search ranks every title at 0 votes",
        ))
    } else {
        None
    }
}

/// The `/health` JSON body (ADDON-02). Always paired with 200 + `no-store` — liveness never fails; the
/// body carries the real state. Pure, so the decision is unit-testable without an HTTP round-trip.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn health_body(
    dataset_loaded: bool,
    catalog_fresh: bool,
    schema_suspect: bool,
    facts_unusable: bool,
    store_unusable: bool,
    rows_unusable: bool,
    votes_unusable: bool,
    votes_pending: bool,
) -> String {
    match health_state(
        dataset_loaded,
        catalog_fresh,
        schema_suspect,
        facts_unusable,
        store_unusable,
        rows_unusable,
        votes_unusable,
        votes_pending,
    ) {
        None => r#"{"status":"ok"}"#.to_owned(),
        Some((reason, detail)) => {
            format!(r#"{{"status":"degraded","reason":"{reason}","detail":"{detail}"}}"#)
        }
    }
}

fn embed_health(state: &AppState) -> Option<(&'static str, &'static str)> {
    state.embed.as_ref().filter(|embed| embed.unready()).map(|_| {
        (
            "embed_unavailable",
            "the configured embedding engine has not passed its corpus identity and inference canary",
        )
    })
}

fn state_health(state: &AppState) -> Option<(&'static str, &'static str)> {
    health_state(
        state.dataset.is_some(),
        state.catalog.fresh(),
        state.catalog.schema_suspect(),
        state.index.as_ref().is_some_and(|index| index.facts_unusable()),
        state.index.as_ref().is_some_and(|index| index.store_unusable()),
        state.index.as_ref().is_some_and(|index| index.rows_unusable()),
        state.index.as_ref().is_some_and(|index| index.votes_unusable()),
        state.index.as_ref().is_some_and(|index| index.votes_pending()),
    )
    .or_else(|| embed_health(state))
}

fn state_health_body(state: &AppState) -> String {
    match state_health(state) {
        None => r#"{"status":"ok"}"#.to_owned(),
        Some((reason, detail)) => {
            format!(r#"{{"status":"degraded","reason":"{reason}","detail":"{detail}"}}"#)
        }
    }
}

/// Log `/health`'s answer when it changes, and only then: one line when the addon goes degraded (with
/// the reason), one when it recovers. The state is what an operator needs; a line per request would
/// repeat it thousands of times. Checked where the answer can move — after a catalog refresh — and
/// where it is read, so a schema-break window that has quietly expired is reported the next time
/// anyone looks, with no timer running.
pub(crate) fn note_catalog_health(state: &AppState) {
    note_health(state);
}

#[cfg(feature = "embedded-model")]
pub(crate) fn note_embed_health(state: &AppState) {
    note_health(state);
}

fn note_health(state: &AppState) {
    let now = state_health(state);
    let slug = now.map_or("ok", |(reason, _)| reason);
    let mut last = crate::util::lock(&state.health);
    if *last == slug {
        return;
    }
    match now {
        Some((reason, detail)) => eprintln!("health degraded: {reason} — {detail}"),
        None => eprintln!("health recovered (was {})", *last),
    }
    *last = slug;
}

/// `GET /catalog/{type}/{id}[/{extra}].json`. The optional extra may carry `country=XX` — the region
/// the Den app forwards for an `auto` install. Public, tokenless; a JustWatch failure degrades to empty
/// rows, never a 5xx, and never touches the dataset.
async fn handle_catalog(
    method: &Method,
    headers: &axum::http::HeaderMap,
    rest: &str,
    query: &str,
    config: &Config,
    state: &Arc<AppState>,
) -> Response {
    let started = Instant::now();
    let rest = rest.strip_suffix(".json").unwrap_or(rest);
    let mut parts = rest.splitn(3, '/'); // type / id / optional extra
    let type_ = parts.next().unwrap_or("");
    let id = parts.next().unwrap_or("");
    let extra = parts.next().unwrap_or("");
    let maturity = match crate::maturity::Policy::from_query(query) {
        Ok(policy) => policy,
        Err(detail) => {
            return json_response(
                serde_json::json!({ "error": "bad_request", "detail": detail }).to_string(),
                StatusCode::BAD_REQUEST,
            )
        }
    };
    if id == titles::CATALOG_ID {
        return handle_title_search(method, headers, type_, extra, state, maturity).await;
    }
    // A fixed-country config wins; an `auto` config takes the forwarded `country` extra; else default.
    let forwarded = extra_value(extra, "country");
    let country = config.country(forwarded.as_deref(), &state.default_country);
    // Stremio pages with `skip`. Anything unparseable is the first page rather than an error: a row is
    // worth serving whole to a client that asked for it oddly.
    let skip = extra_value(extra, "skip").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let answer = state.catalog.metas_json(id, type_, &country, &config.providers).await;
    // A refresh is what moves the catalog's health, so a change is noticed here as it happens.
    note_health(state);
    match answer {
        Some(r) => {
            // Fresh/stale-good rows cache for an hour, and for a day after that a browser shows the row it has
            // while it asks again — a chart a day old is still the chart; an outage-empty/stale fallback caches
            // briefly so a CDN doesn't pin a broken row past JustWatch's recovery.
            let cc = if r.fresh {
                "public, max-age=3600, stale-while-revalidate=86400, stale-if-error=86400"
            } else {
                "public, max-age=60"
            };
            // The phase that produced the row: a JustWatch refresh (timed), or the cache hit that
            // avoided one — and, when the refresh failed, that the body is the last-good copy.
            let mut timing = match r.upstream {
                Some(d) => format!("justwatch;dur={}", ms(d)),
                None => "cache;desc=hit".to_owned(),
            };
            if r.stale {
                timing.push_str(", cache;desc=stale");
            }
            let mut filtered = filter_catalog_maturity(&r.body, type_, state, maturity);
            // A stock Stremio client's genre pick (the manifest's `genre` extra), applied before the page is cut.
            if let Some(genre) = extra_value(extra, "genre").map(|genre| percent_decode(&genre)) {
                let indexes = match loaded_indexes(state).await {
                    Ok(indexes) => indexes,
                    Err(resp) => return *resp,
                };
                filtered = crate::stremio::filter_genre(&filtered, type_, indexes.as_deref(), &genre);
            }
            let mut resp = serve_json_for_policy(
                method,
                headers,
                crate::catalog::page_of(&filtered, skip),
                cc,
                None,
                maturity,
                maturity.restricted() && state.maturity_providers.applies_to(maturity.region),
            )
            .await;
            // Not fresh is the last-good copy or an empty fallback after a failed refresh — the
            // state /health calls `stale_catalog`, so the row carries the same slug.
            if !r.fresh {
                resp.headers_mut().insert(DEGRADED, header::HeaderValue::from_static("stale_catalog"));
            }
            with_timing(resp, &format!("{timing}, total;dur={}", ms(started.elapsed())))
        }
        None => json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND),
    }
}

/// The indexes, loading them if they are not yet; `None` without `INDEX_QUERIES`. A failed load is the 503 to answer.
async fn loaded_indexes(state: &AppState) -> Result<Option<Arc<crate::queries::Indexes>>, Box<Response>> {
    let Some(queries) = state.index.as_ref() else { return Ok(None) };
    match queries.get(|| ()).await {
        Ok((indexes, _)) => Ok(Some(indexes)),
        Err(e) => {
            eprintln!("index load failed: {e}");
            Err(Box::new(unavailable_response(r#"{"error":"index_unavailable"}"#, RELOAD_WAIT)))
        }
    }
}

/// `GET /meta/{movie|series}/{id}.json` — Stremio's `meta` resource, for an IMDb id the store holds or a `tmdb:<n>`
/// id (`stremio::meta_json`). A title atlas knows nothing of is a 404, which a client answers from its other meta
/// addons.
async fn handle_meta(
    method: &Method,
    headers: &axum::http::HeaderMap,
    rest: &str,
    state: &Arc<AppState>,
) -> Response {
    let not_found = || json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    let Some((type_, id)) = rest.strip_suffix(".json").and_then(|rest| rest.split_once('/')) else {
        return not_found();
    };
    let id = percent_decode(id);
    let (Some(media_type), Some(asked)) = (index_media_type(type_), crate::stremio::MetaId::parse(&id))
    else {
        return not_found();
    };
    let indexes = match loaded_indexes(state).await {
        Ok(indexes) => indexes,
        Err(resp) => return *resp,
    };
    let export = state.titles.as_ref().and_then(|titles| titles.index());
    match crate::stremio::meta_json(indexes.as_deref(), export.as_deref(), media_type, &id, asked) {
        Some(meta) => {
            serve_json(method, headers, serde_json::json!({ "meta": meta }).to_string(), DATASET_ANSWER, None)
                .await
        }
        None => not_found(),
    }
}

/// A label row's page size when the caller doesn't say, and the most one page returns.
pub(crate) const ROW_PAGE: usize = 24;
pub(crate) const MAX_ROW_PAGE: usize = 100;

/// One `/index/…` question, parsed before the index loads, so a malformed path never pays for a load.
enum IndexQuestion {
    Taxonomy,
    Schema,
    Rows {
        media_type: den_index::MediaType,
        mood: bool,
        label: String,
    },
    Similar {
        media_type: den_index::MediaType,
        tmdb_id: u32,
    },
    /// One seed's You Might Also Like, paged and as cards (`suggest_json`).
    Suggest {
        media_type: den_index::MediaType,
        tmdb_id: u32,
    },
    Neighbours {
        media_type: den_index::MediaType,
        tmdb_id: u32,
    },
    /// The iconic studios (`studios.rs`).
    Studios,
    /// The award ceremonies (`awards.rs`).
    Awards,
    /// One title's iconic studios.
    TitleStudios {
        media_type: den_index::MediaType,
        tmdb_id: u32,
    },
    /// One title as the corpus describes it (`plotrows::facts_json`).
    Title {
        media_type: den_index::MediaType,
        tmdb_id: u32,
    },
    /// The title's curated primary franchise, with seed-era-first release-ordered mixed members.
    Franchise {
        media_type: den_index::MediaType,
        tmdb_id: u32,
    },
    /// The other versions of the title's story (`versions.rs`).
    Versions {
        media_type: den_index::MediaType,
        tmdb_id: u32,
    },
    /// Answered in `handle_index`, because it waits on den-embed.
    Search,
    /// Answered in `handle_index`, because a leftover theme waits on den-embed.
    Facets,
    /// Search in one request (`search.rs`). Answered in `handle_index`, because it waits on den-embed.
    Query,
    /// The checked-in Kid Home row catalogue. Its sources are ordinary pageable index routes, so the caller's
    /// maturity policy is applied by the same authority as every other discovery answer.
    KidsHome,
    /// A row of the plot facets named in the query (`?ending=bittersweet&tone=bleak`).
    Plot {
        media_type: den_index::MediaType,
    },
    /// A filter question (`filter.rs`): counts, titles or one kind's values under a selection, of one type or
    /// of both (`all`). Its query is read in `handle_index`, before the load, so a malformed one never pays for
    /// it. Answered there.
    Filter {
        scope: crate::filter::Scope,
        route: crate::filter::Route,
    },
}

impl IndexQuestion {
    fn parse(route: &str) -> Option<Self> {
        let parts: Vec<&str> = route.split('/').collect();
        match parts.as_slice() {
            ["taxonomy"] => Some(Self::Taxonomy),
            ["schema"] => Some(Self::Schema),
            ["rows", type_, family, label] => {
                let mood = match *family {
                    "subgenre" => false,
                    "mood" => true,
                    _ => return None,
                };
                Some(Self::Rows { media_type: index_media_type(type_)?, mood, label: percent_decode(label) })
            }
            ["similar", type_, id] => {
                Some(Self::Similar { media_type: index_media_type(type_)?, tmdb_id: id.parse().ok()? })
            }
            ["neighbours", type_, id] => {
                Some(Self::Neighbours { media_type: index_media_type(type_)?, tmdb_id: id.parse().ok()? })
            }
            ["suggest", type_, id] => {
                Some(Self::Suggest { media_type: index_media_type(type_)?, tmdb_id: id.parse().ok()? })
            }
            ["studios"] => Some(Self::Studios),
            ["awards"] => Some(Self::Awards),
            ["studios", type_, id] => {
                Some(Self::TitleStudios { media_type: index_media_type(type_)?, tmdb_id: id.parse().ok()? })
            }
            ["title", type_, id] => {
                Some(Self::Title { media_type: index_media_type(type_)?, tmdb_id: id.parse().ok()? })
            }
            ["franchise", type_, id] => {
                Some(Self::Franchise { media_type: index_media_type(type_)?, tmdb_id: id.parse().ok()? })
            }
            ["versions", type_, id] => {
                Some(Self::Versions { media_type: index_media_type(type_)?, tmdb_id: id.parse().ok()? })
            }
            ["search"] => Some(Self::Search),
            ["facets"] => Some(Self::Facets),
            ["filter", type_, route @ ..] => {
                let route = match route {
                    ["counts"] => crate::filter::Route::Counts,
                    ["titles"] => crate::filter::Route::Titles,
                    ["people"] => crate::filter::Route::People,
                    ["people", "counts"] => crate::filter::Route::PeopleCounts,
                    ["people", "values", kind] => {
                        crate::filter::Route::PeopleValues(crate::filter::people_values_kind(kind)?)
                    }
                    ["values", kind] => {
                        crate::filter::Route::Values(crate::filter::spec(kind).filter(|s| s.searchable())?)
                    }
                    _ => return None,
                };
                Some(Self::Filter { scope: crate::filter::Scope::parse(type_)?, route })
            }
            ["query"] => Some(Self::Query),
            ["kids-home"] => Some(Self::KidsHome),
            ["plot" | "row", type_] => Some(Self::Plot { media_type: index_media_type(type_)? }),
            _ => None,
        }
    }

    /// Routes that scan or rank a material part of the corpus. Metadata, schema and direct keyed lookups stay
    /// outside local-CPU admission, so a ranking wave cannot make cheap index answers unavailable.
    fn cpu_heavy(&self) -> bool {
        matches!(
            self,
            Self::Rows { .. }
                | Self::Similar { .. }
                | Self::Suggest { .. }
                | Self::Neighbours { .. }
                | Self::Search
                | Self::Facets
                | Self::Query
                | Self::Plot { .. }
                | Self::Filter { .. }
        )
    }

    /// `export`, TMDB's daily title export, ranks a row's titles facets.bin has no votes for.
    fn answer(
        &self,
        indexes: &crate::queries::Indexes,
        export: Option<&den_titlesearch::TitleIndex>,
        query: &str,
        maturity: crate::maturity::Policy,
    ) -> String {
        let plot = &indexes.plot;
        let body = match self {
            // The label names only, in the order the TV app builds its browse rows from; it decodes exactly
            // these three fields, so the route keeps its shape. It carries no counts, no coverage and none
            // of the plot-facet axes: `schema` names the route that describes the dataset, so a client that
            // finds this one first is sent there rather than taking a name list for the vocabulary.
            Self::Taxonomy => serde_json::json!({
                "schema": "/index/schema.json",
                "taxonomyVersion": plot.taxonomy_version(),
                "subgenres": plot.subgenre_labels(),
                "moods": plot.mood_labels(),
            }),
            Self::Schema => return indexes.schema_json().to_owned(),
            Self::KidsHome => crate::kids_home::json(),
            Self::Rows { media_type, mood, label } => {
                let maturity_snapshot = indexes.maturity_snapshot(maturity);
                let number = |key: &str, default: usize| {
                    query_param(query, key).and_then(|v| v.parse().ok()).unwrap_or(default)
                };
                let (skip, limit) = (number("skip", 0), number("limit", ROW_PAGE).min(MAX_ROW_PAGE));
                let floor = den_index::DISPLAY_CONFIDENCE_FLOOR;
                let eligible = |id, kind| indexes.eligible_in(&maturity_snapshot, (kind, id));
                let titles = if *mood {
                    plot.titles_with_mood_where(
                        label,
                        Some(*media_type),
                        floor,
                        0,
                        indexes.population,
                        eligible,
                    )
                } else {
                    plot.titles_with_subgenre_where(
                        label,
                        Some(*media_type),
                        floor,
                        0,
                        indexes.population,
                        eligible,
                    )
                };
                let total = titles.len();
                let family = if *mood { "mood" } else { "subgenre" };
                let constraints = [(family.to_owned(), label.clone())];
                serde_json::json!({
                    "ids": titles.iter().skip(skip).take(limit).map(|&(id, _)| id).collect::<Vec<u32>>(),
                    "total": total,
                    "coverage": crate::schema::row_coverage(indexes, *media_type, &constraints),
                })
            }
            Self::Similar { media_type, tmdb_id } => {
                similar_json_with_policy(indexes, *media_type, *tmdb_id, query, maturity)
            }
            Self::Suggest { media_type, tmdb_id } => {
                suggest_json(indexes, *media_type, *tmdb_id, query, maturity)
            }
            // A title the corpus has no card for is answered, not refused: `indexed: false` says Den has nothing
            // on it, which is not the same as it not existing. Wikidata's name for it rides along where the store
            // carries one (`unindexed_title_json`).
            Self::Title { media_type, tmdb_id } => {
                let maturity_snapshot = indexes.maturity_snapshot(maturity);
                let mut title = match crate::plotrows::facts_json(indexes, (*media_type, *tmdb_id)) {
                    Some(mut title) => {
                        title["indexed"] = serde_json::json!(true);
                        if let Some(versions) = crate::versions::summary_json_in(
                            indexes,
                            export,
                            (*media_type, *tmdb_id),
                            &maturity_snapshot,
                        ) {
                            title["otherVersions"] = versions;
                        }
                        title
                    }
                    None => unindexed_title_json(indexes, *media_type, *tmdb_id),
                };
                // Keep the published baseline and box-local provider observations distinguishable. The effective
                // value is what eligibility used for this explicit region; `null` remains distinct from age 0.
                let key = (*media_type, *tmdb_id);
                title["minimumAge"] =
                    serde_json::json!(indexes.effective_minimum_age_in(&maturity_snapshot, key));
                title["maturityRatings"] = serde_json::json!(indexes.maturity_ratings(key));
                let runtime = indexes.runtime_maturity_ratings_in(&maturity_snapshot, key);
                if !runtime.is_empty() {
                    title["publicMinimumAge"] = serde_json::json!(indexes.minimum_age(key));
                    title["runtimeMaturityRatings"] = serde_json::json!(runtime);
                }
                // Whether the request's policy may open this title directly (detail, play, download): every client
                // asks this one answer rather than re-deriving it (den-spec profiles-v1 §5).
                title["eligible"] = serde_json::json!(maturity.allows_direct(
                    indexes.effective_minimum_age_in(&maturity_snapshot, key),
                    |band| indexes.kid_audience_relevant(key, band),
                    || indexes.kid_vetoed(key),
                ));
                title
            }
            Self::Franchise { media_type, tmdb_id } => {
                crate::franchises::route_json_with_policy(indexes, (*media_type, *tmdb_id), maturity)
            }
            Self::Versions { media_type, tmdb_id } => {
                crate::versions::route_json_with_policy(indexes, export, (*media_type, *tmdb_id), maturity)
            }
            // The plain plot neighbours the tvOS app splices in after an exact title match.
            Self::Neighbours { media_type, tmdb_id } => {
                let maturity_snapshot = indexes.maturity_snapshot(maturity);
                let k = query_param(query, "k")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(NEIGHBOUR_K)
                    .min(MAX_NEIGHBOUR_K);
                let ids: Vec<u32> = plot
                    .nearest_where(*tmdb_id, *media_type, MAX_NEIGHBOUR_K, |id, kind| {
                        indexes.eligible_in(&maturity_snapshot, (kind, id))
                    })
                    .iter()
                    .take(k)
                    .map(|n| n.tmdb_id)
                    .collect();
                serde_json::json!({ "ids": ids })
            }
            Self::Studios => crate::studios::list_json(indexes),
            Self::Awards => crate::awards::list_json(indexes),
            Self::TitleStudios { media_type, tmdb_id } => {
                crate::studios::title_json(indexes, *media_type, *tmdb_id)
            }
            Self::Plot { media_type } => {
                let number = |key: &str, default: usize| {
                    query_param(query, key).and_then(|v| v.parse().ok()).unwrap_or(default)
                };
                crate::plotrows::row_with_policy(
                    indexes,
                    export,
                    *media_type,
                    &row_constraints(query),
                    number("skip", 0),
                    number("limit", ROW_PAGE).min(MAX_ROW_PAGE),
                    maturity,
                )
            }
            Self::Search | Self::Facets | Self::Query | Self::Filter { .. } => {
                unreachable!("answered in handle_index")
            }
        };
        body.to_string()
    }
}

/// A browse row's constraints: every query pair but paging and policy.
fn row_constraints(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(key, _)| {
            !matches!(*key, "skip" | "limit" | "maximumAge" | "unknownRatings" | "region" | "kidAudience")
        })
        // Form-encoded, as a browser's URLSearchParams writes it: a space is a `+`.
        .map(|(key, value)| (percent_decode(key), percent_decode(&value.replace('+', " "))))
        .collect()
}

/// `/index/similar`'s answer. The row is computed once and memoised, so a later page is a slice rather than
/// a rescore. `skip`/`limit` because the rail is scrolled: a fixed twenty where hundreds exist reads as
/// broken. Absent both, the answer is the first screenful, which is what every existing caller already
/// expects.
///
/// `ids` and `total` are the seed type's row, exactly as they have always been, and every client reads them.
/// `mixed` and `mixedTotal` sit beside them, never instead: the row with films and series mixed, typed, paged
/// the same way.
#[cfg(test)]
pub(crate) fn similar_json(
    indexes: &crate::queries::Indexes,
    media_type: den_index::MediaType,
    tmdb_id: u32,
    query: &str,
) -> serde_json::Value {
    similar_json_with_policy(indexes, media_type, tmdb_id, query, crate::maturity::Policy::default())
}

pub(crate) fn similar_json_with_policy(
    indexes: &crate::queries::Indexes,
    media_type: den_index::MediaType,
    tmdb_id: u32,
    query: &str,
    maturity: crate::maturity::Policy,
) -> serde_json::Value {
    let (row, mixed) = indexes.more_like_this_rows_with_policy(tmdb_id, media_type, maturity);
    let skip = query_param(query, "skip").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit = query_param(query, "limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(SIMILAR_PAGE)
        .min(den_index::MAX_ROW);
    let page: Vec<u32> = row.iter().copied().skip(skip).take(limit).collect();
    let mixed_page: Vec<(u32, den_index::MediaType)> =
        mixed.iter().skip(skip).take(limit).map(|&(media, id)| (id, media)).collect();
    serde_json::json!({
        "ids": page,
        "total": row.len(),
        "mixed": titles_json(&mixed_page),
        "mixedTotal": mixed.len(),
    })
}

/// `/index/suggest/<type>/<id>.json`: one seed's You Might Also Like with films and series mixed — the row
/// `POST /index/suggest.json` answers as a seed's `mixed` — paged like `/index/similar`, and each title as the
/// card a client draws. A GET, so a title page's row is cached like every other index answer, and cards, so
/// the row needs no metadata request per title. `mixed` names every title of the page; `titles` holds the
/// cards of those the corpus has one for, in the same order.
pub(crate) fn suggest_json(
    indexes: &crate::queries::Indexes,
    media_type: den_index::MediaType,
    tmdb_id: u32,
    query: &str,
    maturity: crate::maturity::Policy,
) -> serde_json::Value {
    let row = indexes.you_might_also_like_with_policy(tmdb_id, media_type, true, maturity);
    let seed = (media_type, tmdb_id);
    let skip = query_param(query, "skip").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit = query_param(query, "limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(SIMILAR_PAGE)
        .min(den_index::MAX_ROW);
    let page: Vec<(den_index::MediaType, u32)> =
        row.iter().copied().filter(|&key| key != seed).skip(skip).take(limit).collect();
    let titles: Vec<serde_json::Value> = page
        .iter()
        .filter_map(|&key| {
            let card = indexes.cards.as_ref()?.get(&key)?;
            Some(crate::plotrows::title_json(indexes, key, card))
        })
        .collect();
    let refs: Vec<(u32, den_index::MediaType)> = page.iter().map(|&(media, id)| (id, media)).collect();
    serde_json::json!({
        "mixed": titles_json(&refs),
        "titles": titles,
        "total": row
            .iter()
            .filter(|&&key| key != seed)
            .count(),
    })
}

/// A Stremio type in a path, as the index names it.
fn index_media_type(type_: &str) -> Option<den_index::MediaType> {
    match type_ {
        "movie" => Some(den_index::MediaType::Movie),
        "series" => Some(den_index::MediaType::Tv),
        _ => None,
    }
}

/// How many titles semantic search returns (the tvOS app's own `k`); plain neighbours by default and at most;
/// the facet lane's cap; pooled suggestions by default.
pub(crate) const SEMANTIC_K: usize = 24;
pub(crate) const NEIGHBOUR_K: usize = 12;
/// One screenful of More Like This, when the caller asks for no page.
pub(crate) const SIMILAR_PAGE: usize = 20;
pub(crate) const MAX_NEIGHBOUR_K: usize = 50;
pub(crate) const FACET_LIMIT: usize = 50;
const SUGGEST_LIMIT: usize = 20;
/// The most titles one POST may name, and the most seeds a suggestion takes (the tvOS app's own cap).
pub(crate) const MAX_TITLES: usize = 500;
pub(crate) const MAX_SEEDS: usize = 8;

fn stremio_type(media_type: den_index::MediaType) -> &'static str {
    match media_type {
        den_index::MediaType::Movie => "movie",
        den_index::MediaType::Tv => "series",
    }
}

/// `/index/title` for a title the store has no card for: `{type, id, indexed: false}`, plus Wikidata's
/// `title`, `year` and `originalTitle` and `source: "wikidata"` where the store's optional `wd_name_*`
/// sections name it. Those names are CC0 and never TMDB's, so they may reach an assistant; they are only
/// ever read here, by key, and never searched, browsed, ranked or counted.
fn unindexed_title_json(
    indexes: &crate::queries::Indexes,
    media_type: den_index::MediaType,
    tmdb_id: u32,
) -> serde_json::Value {
    let mut answer = serde_json::json!({ "type": stremio_type(media_type), "id": tmdb_id, "indexed": false });
    let view = indexes.store.view();
    // `MappedStore::check` read the sections at load, so an error here is only their absence.
    let (Ok(names), Ok(strings)) = (view.wikidata_names(), view.strings()) else { return answer };
    let Some(name) = names.get(u8::from(media_type == den_index::MediaType::Tv), tmdb_id) else {
        return answer;
    };
    let Some(title) = strings.get(name.title) else { return answer };
    answer["title"] = title.into();
    if let Some(year) = name.year {
        answer["year"] = year.into();
    }
    if let Some(original) = name.original.and_then(|id| strings.get(id)) {
        answer["originalTitle"] = original.into();
    }
    answer["source"] = "wikidata".into();
    answer
}

/// Titles of mixed types, as `[{"type","id"}]`.
fn titles_json(titles: &[(u32, den_index::MediaType)]) -> serde_json::Value {
    titles
        .iter()
        .map(|&(id, media_type)| serde_json::json!({ "type": stremio_type(media_type), "id": id }))
        .collect()
}

/// A query-string value as text: `+` is a space there (a browser's URLSearchParams writes one), then `%XX`
/// escapes.
fn query_text(query: &str, key: &str) -> String {
    query_param(query, key).map(|v| percent_decode(&v.replace('+', " "))).unwrap_or_default()
}

/// Embed text through den-embed the way `/embed` does — the corpus's own model and quantiser — under the same
/// permits and deadline, answered from `embed_memo` when this text was embedded for this dataset's space
/// already. Only a vector as wide as the dataset's is kept, so a den-embed answering in another width is asked
/// again rather than remembered.
async fn embed_query(state: &AppState, text: &str) -> Result<Vec<i8>, String> {
    let key = state.dataset.as_ref().map(|ds| {
        (crate::cache::EmbedMemo::key(&ds.meta.semantic_query_space(), text), ds.meta.dims as usize)
    });
    if let Some(vector) = key.as_ref().and_then(|(key, _)| state.embed_memo.get(key)) {
        return Ok(vector);
    }
    let vector = embed_upstream(state, text).await?;
    if let Some((key, dims)) = key {
        if vector.len() == dims {
            state.embed_memo.put(key, vector.clone());
        }
    }
    Ok(vector)
}

/// One den-embed call, never from the memo.
async fn embed_upstream(state: &AppState, text: &str) -> Result<Vec<i8>, String> {
    #[derive(serde::Deserialize)]
    struct Embedded {
        vector: Vec<i8>,
    }
    let proxy = state.embed.as_ref().ok_or("EMBED_URL is unset")?;
    let _permit = tokio::time::timeout(crate::EMBED_WAIT, proxy.inflight.clone().acquire_owned())
        .await
        .map_err(|_| "den-embed is busy")?
        .map_err(|_| "den-embed permits are closed")?;
    let body = serde_json::to_vec(&serde_json::json!({ "text": text })).map_err(|e| e.to_string())?;
    let resp = proxy.call("/embed", body.into(), None).await.map_err(|e| format!("den-embed: {e}"))?;
    if !resp.status.is_success() {
        return Err(format!("den-embed answered HTTP {}", resp.status));
    }
    serde_json::from_slice::<Embedded>(&resp.body)
        .map(|embedded| embedded.vector)
        .map_err(|e| format!("den-embed body: {e}"))
}

/// One bounded den-embed batch. Library coverage is one model batch rather than 32 requests competing for the
/// same four permits (and timing out in their own queue), while still sharing one permit with interactive search.
async fn embed_batch_upstream(state: &AppState, texts: &[String]) -> Result<Vec<Vec<i8>>, String> {
    #[derive(serde::Deserialize)]
    struct Embedded {
        vectors: Vec<Vec<i8>>,
    }
    let proxy = state.embed.as_ref().ok_or("EMBED_URL is unset")?;
    let _permit = tokio::time::timeout(crate::EMBED_WAIT, proxy.inflight.clone().acquire_owned())
        .await
        .map_err(|_| "den-embed is busy")?
        .map_err(|_| "den-embed permits are closed")?;
    let body = serde_json::to_vec(&serde_json::json!({ "texts": texts })).map_err(|e| e.to_string())?;
    let resp =
        proxy.call("/embed/batch", body.into(), None).await.map_err(|e| format!("den-embed batch: {e}"))?;
    if !resp.status.is_success() {
        return Err(format!("den-embed batch answered HTTP {}", resp.status));
    }
    serde_json::from_slice::<Embedded>(&resp.body)
        .map(|embedded| embedded.vectors)
        .map_err(|e| format!("den-embed batch body: {e}"))
}

/// Wake den-embed as the indexes load on a query, which with the indexes loaded at start (`load_at_start`) is
/// only a query that beat that load; the search that comes next would wait on den-embed's model otherwise.
fn warm_embed(state: &Arc<AppState>) {
    if state.embed.is_none() {
        return;
    }
    let state = Arc::clone(state);
    // Past the memo: a remembered "warm" would wake nothing.
    tokio::spawn(async move {
        if let Err(e) = embed_upstream(&state, "warm").await {
            eprintln!("den-embed warm-up failed: {e}");
        }
    });
}

/// Semantic search in one request: embed the query, then the plot index's nearest titles to it — the tvOS
/// app's `semanticSearch` — each with its score, and the mean and standard deviation of the whole scan, so a
/// client can drop what barely stands out from this query's own spread. The error is why den-embed couldn't
/// answer.
async fn search_answer(
    state: &AppState,
    indexes: Arc<crate::queries::Indexes>,
    query: &str,
    maturity: crate::maturity::Policy,
) -> Result<String, crate::admission::RunError> {
    let text = query_text(query, "q");
    if text.trim().chars().count() < 2 {
        return Ok(serde_json::json!({ "titles": [] }).to_string());
    }
    let media_type = query_param(query, "type").and_then(|t| index_media_type(&t));
    let vector = embed_query(state, &text).await.map_err(crate::admission::RunError::Failed)?;
    let maturity = indexes.maturity_snapshot(maturity);
    state
        .admission
        .cpu(move || {
            let (neighbours, stats) = indexes.plot.scan_semantic_vector(
                &vector,
                |id, kind| {
                    media_type.is_none_or(|want| want == kind) && indexes.eligible_in(&maturity, (kind, id))
                },
                SEMANTIC_K,
            );
            let titles: Vec<serde_json::Value> = neighbours
                .iter()
                .map(|n| {
                    serde_json::json!({ "type": stremio_type(n.media_type), "id": n.tmdb_id, "score": n.score })
                })
                .collect();
            serde_json::json!({ "titles": titles, "mean": stats.mean, "sd": stats.sd }).to_string()
        })
        .await
}

/// `GET /index/query.json?q=&type=&skip=&limit=` — search in one request (`search.rs`), and how long its parts took
/// as Server-Timing entries. The query is embedded only when den-embed answers; without it the plot vectors simply
/// don't score. `early` is the whole query's embedding, started as the request arrived (`handle_index`): it is what
/// the vectors are asked about unless the query names something, and a cold den-embed then loads its model while
/// the indexes load rather than after. The ranking itself runs off the request threads. The flag says den-embed was
/// asked and did not answer, so the ranking went without the vectors.
async fn query_answer(
    state: &AppState,
    indexes: Arc<crate::queries::Indexes>,
    query: &str,
    early: Option<tokio::task::JoinHandle<Result<Vec<i8>, String>>>,
    maturity: crate::maturity::Policy,
) -> Result<(String, String, bool), crate::admission::RunError> {
    let text = query_text(query, "q");
    let media_type = query_param(query, "type").and_then(|t| index_media_type(&t));
    let number =
        |key: &str, default: usize| query_param(query, key).and_then(|v| v.parse().ok()).unwrap_or(default);
    let (skip, limit) =
        (number("skip", 0), number("limit", crate::search::PAGE).min(crate::search::MAX_PAGE));
    let parsing = Instant::now();
    let mut parsed = crate::search::parse(&text, &indexes);
    // `year_min` / `year_max` — the STRUCTURED way to bound a release year, for a caller that has already
    // worked out what the user meant. Atlas reads a handful of words itself ("recent", "classic", a bare
    // year) because the TV's search box has nothing else; it deliberately does not grow a natural-language
    // date parser, because an LLM client turns "something from before I was born" or "the last five years"
    // into these two numbers far better than a word list ever will. Given explicitly, they win over anything
    // the text said.
    if let Some(min) = query_param(query, "year_min").and_then(|v| v.parse().ok()) {
        parsed.set_year_min(min);
    }
    if let Some(max) = query_param(query, "year_max").and_then(|v| v.parse().ok()) {
        parsed.set_year_max(max);
    }
    // `language` is a parameter and never a word. A demonym read from prose picks the wrong axis about half
    // the time — "spanish" as a country misses 1,138 Spanish-language titles made outside Spain — and only
    // the caller knows which was meant.
    if let Some(code) = query_param(query, "language").filter(|c| c.len() == 2) {
        parsed.set_language(&code);
    }
    if let Some(minutes) = query_param(query, "runtime_max").and_then(|v| v.parse().ok()) {
        parsed.set_runtime_max(minutes);
    }
    // A broadcaster's Wikidata Q-id, with or without the Q ("Q1193900" or "1193900").
    if let Some(qid) = query_param(query, "broadcaster")
        .map(|v| v.trim_start_matches(['Q', 'q']).to_owned())
        .and_then(|v| v.parse().ok())
    {
        parsed.set_broadcaster(qid);
    }
    let (ignored, mut unknown) = query_unapplied(&indexes, query);
    unknown.extend(parsed.unapplied_exclusions().iter().map(|phrase| format!("not:{phrase}")));
    let parsed_in = parsing.elapsed();
    let embedding = Instant::now();
    let unembedded = |e: String| eprintln!("search query left unembedded: {e}");
    let vector = match (parsed.embed_text(), early) {
        (Some(words), Some(early)) if words == parsed.text() => {
            early.await.map_err(|e| e.to_string()).and_then(|embedded| embedded).map_err(unembedded).ok()
        }
        (Some(words), _) if state.embed.as_ref().is_some_and(EmbedProxy::available) => {
            embed_query(state, words).await.map_err(unembedded).ok()
        }
        _ => None,
    };
    let unembedded = vector.is_none()
        && state.embed.as_ref().is_some_and(EmbedProxy::available)
        && parsed.embed_text().is_some();
    let embedded_in = embedding.elapsed();
    let answering = Instant::now();
    let titles = state.titles.as_ref().and_then(|t| t.index());
    let body = state
        .admission
        .cpu(move || {
            let mut answer = crate::search::answer_with_policy(
                &indexes,
                titles.as_deref(),
                &parsed,
                media_type,
                vector.as_deref(),
                skip,
                limit,
                maturity,
            );
            answer["ignored"] = serde_json::json!(ignored);
            if !unknown.is_empty() {
                answer["unknownValues"] = serde_json::json!(unknown);
            }
            answer.to_string()
        })
        .await?;
    let timing = format!(
        "parse;dur={}, embed;dur={}, answer;dur={}",
        ms(parsed_in),
        ms(embedded_in),
        ms(answering.elapsed())
    );
    Ok((body, timing, unembedded))
}

/// Every parameter `/index/query.json` reads.
const QUERY_PARAMS: [&str; 13] = [
    "q",
    "type",
    "skip",
    "limit",
    "year_min",
    "year_max",
    "language",
    "runtime_max",
    "broadcaster",
    "maximumAge",
    "unknownRatings",
    "region",
    "kidAudience",
];

/// What a query's parameters asked for and the answer does not reflect, as the filter routes report it:
/// `ignored` names each parameter the route does not read or could not read (`country=FI`, `type=film`,
/// `year_min=soon`, a three-letter `language`), and `unknownValues` a language no title is in, which still
/// filters and so leaves only the titles with no language on record. Without these a caller that sent
/// `country=FI` gets an answer that looks like Finland's.
fn query_unapplied(indexes: &crate::queries::Indexes, query: &str) -> (Vec<String>, Vec<String>) {
    let mut ignored: Vec<String> = Vec::new();
    let mut ignore = |key: &str| {
        if !ignored.iter().any(|k| k == key) {
            ignored.push(key.to_owned());
        }
    };
    for key in query.split('&').filter(|kv| !kv.is_empty()).map(|kv| kv.split('=').next().unwrap_or(kv)) {
        if !QUERY_PARAMS.contains(&key) {
            ignore(key);
        }
    }
    let unread = |key: &str, reads: fn(&str) -> bool| query_param(query, key).is_some_and(|v| !reads(&v));
    let number = |v: &str| v.parse::<u64>().is_ok();
    for (key, reads) in [
        ("type", (|v: &str| index_media_type(v).is_some()) as fn(&str) -> bool),
        ("skip", number),
        ("limit", number),
        ("year_min", |v| v.parse::<u16>().is_ok()),
        ("year_max", |v| v.parse::<u16>().is_ok()),
        ("language", |v| v.len() == 2),
        ("runtime_max", |v| v.parse::<u32>().is_ok()),
        ("broadcaster", |v| v.trim_start_matches(['Q', 'q']).parse::<u32>().is_ok()),
    ] {
        if unread(key, reads) {
            ignore(key);
        }
    }
    let mut unknown = Vec::new();
    if let (Some(code), Some(facets)) =
        (query_param(query, "language").filter(|c| c.len() == 2), indexes.facets.as_ref())
    {
        let code = code.to_ascii_lowercase();
        if !facets.value_counts("language").iter().any(|(language, _)| *language == code) {
            unknown.push(format!("language:{code}"));
        }
    }
    (ignored, unknown)
}

/// The facet lane — the tvOS app's attribute search: `/index/query.json`'s answer to the same words, its first
/// `FACET_LIMIT` hits as ids. One reading and one ranking serve both routes, so a negated genre, a label, a
/// person or a contested title reading means the same thing on each. `facet` is null, and nothing is ranked,
/// when the words name no type, country, decade or year. The flag says den-embed was asked and did not answer.
async fn facets_answer(
    state: &AppState,
    indexes: Arc<crate::queries::Indexes>,
    query: &str,
    maturity: crate::maturity::Policy,
) -> Result<(String, bool), crate::admission::RunError> {
    let none = || serde_json::json!({ "facet": null, "titles": [] }).to_string();
    let text = query_text(query, "q");
    if !crate::search::parse(&text, &indexes).names_a_facet() {
        return Ok((none(), false));
    }
    let asked = format!("q={}&limit={FACET_LIMIT}", query_param(query, "q").unwrap_or_default());
    let (body, _, unranked) = query_answer(state, indexes, &asked, None, maturity).await?;
    let answer: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| crate::admission::RunError::Failed(e.to_string()))?;
    let parse = &answer["parse"];
    let titles: Vec<serde_json::Value> = answer["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|hit| serde_json::json!({ "type": hit["type"], "id": hit["id"] }))
        .collect();
    let body = serde_json::json!({
        "facet": {
            "mediaType": parse["mediaType"],
            "country": parse["country"],
            "decade": parse["decade"],
            "leftover": parse["leftover"],
        },
        "titles": titles,
    })
    .to_string();
    Ok((body, unranked))
}

/// A title named in a POST body: `{"type":"movie"|"series","id":…}`.
#[derive(serde::Deserialize)]
struct TitleRef {
    #[serde(rename = "type")]
    type_: String,
    id: u32,
}

impl TitleRef {
    fn key(&self) -> Option<(u32, den_index::MediaType)> {
        Some((self.id, index_media_type(&self.type_)?))
    }
}

fn keys(titles: &[TitleRef]) -> Vec<(u32, den_index::MediaType)> {
    titles.iter().filter_map(TitleRef::key).collect()
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, String> {
    serde_json::from_slice(body).map_err(|e| e.to_string())
}

fn at_most(titles: &[TitleRef], max: usize, what: &str) -> Result<(), String> {
    if titles.len() > max {
        return Err(format!("at most {max} {what}"));
    }
    Ok(())
}

/// `{"titles":[…]}` → each title's labels (null when the index doesn't hold it), for the top-genres rollup and
/// More Like This's theme rerank.
fn answer_labels(indexes: &crate::queries::Indexes, body: &[u8]) -> Result<serde_json::Value, String> {
    #[derive(serde::Deserialize)]
    struct Body {
        titles: Vec<TitleRef>,
    }
    let body: Body = parse_body(body)?;
    at_most(&body.titles, MAX_TITLES, "titles")?;
    let labels: Vec<serde_json::Value> = body
        .titles
        .iter()
        .map(|t| {
            t.key().and_then(|(id, media_type)| indexes.plot.labels(id, media_type)).map_or(
                serde_json::Value::Null,
                |l| {
                    serde_json::json!({
                        "primaryGenre": l.primary_genre,
                        "animated": l.animated,
                        "subgenres": l.subgenres,
                        "moods": l.moods,
                    })
                },
            )
        })
        .collect();
    Ok(serde_json::json!({ "labels": labels }))
}

/// `{"space"?,"liked","disliked","candidates"}` → per candidate, its taste boost toward the liked titles and
/// its closeness to the disliked ones — both the tvOS app's `TasteVector.boost` (cosine to the centroid,
/// clamped at 0; 0 when the index lacks the title). The client applies its weights. `space` is `plot` (the
/// browse rows) or `premise` (More Like This; plot when the dataset has no premise index).
fn answer_score(indexes: &crate::queries::Indexes, body: &[u8]) -> Result<serde_json::Value, String> {
    #[derive(serde::Deserialize)]
    struct Body {
        #[serde(default)]
        space: Option<String>,
        #[serde(default)]
        liked: Vec<TitleRef>,
        #[serde(default)]
        disliked: Vec<TitleRef>,
        candidates: Vec<TitleRef>,
    }
    let body: Body = parse_body(body)?;
    for (list, what) in
        [(&body.liked, "liked"), (&body.disliked, "disliked"), (&body.candidates, "candidates")]
    {
        at_most(list, MAX_TITLES, what)?;
    }
    let (space, index) = match body.space.as_deref() {
        None | Some("plot") => ("plot", &indexes.plot),
        Some("premise") => indexes.premise.as_ref().map_or(("plot", &indexes.plot), |p| ("premise", p)),
        Some(other) => return Err(format!("unknown space {other:?}")),
    };
    let liked = index.centroid(&keys(&body.liked));
    let disliked = index.centroid(&keys(&body.disliked));
    let boost = |centroid: &Option<Vec<f64>>, (id, media_type): (u32, den_index::MediaType)| {
        centroid.as_ref().map_or(0.0, |c| index.taste_boost(id, media_type, c))
    };
    let scores: Vec<serde_json::Value> = body
        .candidates
        .iter()
        .map(|t| match t.key() {
            Some(key) => serde_json::json!({ "taste": boost(&liked, key), "dislike": boost(&disliked, key) }),
            None => serde_json::json!({ "taste": 0.0, "dislike": 0.0 }),
        })
        .collect();
    Ok(serde_json::json!({ "space": space, "scores": scores }))
}

/// `{"seeds","exclude"?,"limit"?}` → structural affinity for each seed (ids of the seed's type), minus the
/// seeds and excluded titles, and those lists pooled in seed order — You Might Also Like. More Like This is
/// appended as coverage/fallback, rather than being mistaken for the affinity order; the client blends in TMDB's.
fn answer_suggest(indexes: &crate::queries::Indexes, body: &[u8]) -> Result<serde_json::Value, String> {
    #[derive(serde::Deserialize)]
    struct Body {
        seeds: Vec<TitleRef>,
        #[serde(default)]
        exclude: Vec<TitleRef>,
        #[serde(default)]
        limit: Option<usize>,
    }
    let body: Body = parse_body(body)?;
    at_most(&body.seeds, MAX_SEEDS, "seeds")?;
    at_most(&body.exclude, MAX_TITLES, "excluded titles")?;
    let seeds = keys(&body.seeds);
    let mut excluded: std::collections::HashSet<_> = keys(&body.exclude).into_iter().collect();
    excluded.extend(seeds.iter().copied());
    let limit = body.limit.unwrap_or(SUGGEST_LIMIT).min(MAX_TITLES);
    let (per_seed, pooled) = suggest_pool(&seeds, &excluded, limit, |id, media_type| {
        indexes.you_might_also_like(id, media_type, false).iter().map(|&(_, id)| id).collect()
    });
    // Beside the fields every client reads, never instead of them: the same pooling over the rows that mix
    // films and series.
    let (mixed, pooled_mixed) = suggest_pool_mixed(&seeds, &excluded, limit, |id, media_type| {
        indexes.you_might_also_like(id, media_type, true).iter().map(|&(media, id)| (id, media)).collect()
    });
    let per_seed: Vec<serde_json::Value> = per_seed
        .iter()
        .zip(&mixed)
        .map(|((seed, ids), (_, mixed))| {
            serde_json::json!({ "seed": titles_json(&[*seed])[0], "ids": ids, "mixed": titles_json(mixed) })
        })
        .collect();
    Ok(serde_json::json!({
        "perSeed": per_seed,
        "pooled": titles_json(&pooled),
        "pooledMixed": titles_json(&pooled_mixed),
    }))
}

/// A title as a request names it: its TMDB id and type.
type TitleKey = (u32, den_index::MediaType);

/// `suggest_pool` over rows that may mix films and series: each seed's row minus the excluded titles, and
/// those rows pooled in seed order up to `limit`.
pub(crate) fn suggest_pool_mixed(
    seeds: &[TitleKey],
    excluded: &std::collections::HashSet<TitleKey>,
    limit: usize,
    row: impl Fn(u32, den_index::MediaType) -> Vec<TitleKey>,
) -> (Vec<(TitleKey, Vec<TitleKey>)>, Vec<TitleKey>) {
    let per_seed: Vec<(TitleKey, Vec<TitleKey>)> = seeds
        .iter()
        .map(|&(id, media_type)| {
            let titles = row(id, media_type).into_iter().filter(|title| !excluded.contains(title));
            ((id, media_type), titles.collect())
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    let pooled: Vec<TitleKey> = per_seed
        .iter()
        .flat_map(|(_, titles)| titles)
        .copied()
        .filter(|t| seen.insert(*t))
        .take(limit)
        .collect();
    (per_seed, pooled)
}

/// Each seed's affinity row (`row`) minus the excluded titles, and those rows pooled in seed order up to
/// `limit` — You Might Also Like. The playground pools its tuned rows through this too.
pub(crate) type SuggestPool =
    (Vec<((u32, den_index::MediaType), Vec<u32>)>, Vec<(u32, den_index::MediaType)>);

pub(crate) fn suggest_pool(
    seeds: &[(u32, den_index::MediaType)],
    excluded: &std::collections::HashSet<(u32, den_index::MediaType)>,
    limit: usize,
    row: impl Fn(u32, den_index::MediaType) -> Vec<u32>,
) -> SuggestPool {
    let per_seed: Vec<((u32, den_index::MediaType), Vec<u32>)> = seeds
        .iter()
        .map(|&(id, media_type)| {
            let ids = row(id, media_type).into_iter().filter(|&n| !excluded.contains(&(n, media_type)));
            ((id, media_type), ids.collect())
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut pooled = Vec::new();
    'pool: for &((_, media_type), ref ids) in &per_seed {
        for &id in ids {
            if seen.insert((id, media_type)) {
                pooled.push((id, media_type));
                if pooled.len() == limit {
                    break 'pool;
                }
            }
        }
    }
    (per_seed, pooled)
}

/// The most a `/recommend` body may carry: a large library and everything it owns, with room to spare.
const RECOMMEND_BODY: usize = 512 * 1024;

/// `POST /recommend` — the titles a featured surface leads with, ranked (`recommend.rs`). Uncached, and off
/// (404) unless `INDEX_QUERIES` is set, like the other questions that name a library's titles. The install's
/// config decides which services' lists are read when the household has picked none.
async fn handle_recommend(state: &Arc<AppState>, config: Config, req: Request) -> Response {
    let started = Instant::now();
    let rid = request_id(req.headers()).map(|rid| format!(" rid={rid}")).unwrap_or_default();
    let Some(queries) = state.index.as_ref() else {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    };
    let bad = |detail: String| {
        json_response(
            serde_json::json!({ "error": "bad_request", "detail": detail }).to_string(),
            StatusCode::BAD_REQUEST,
        )
    };
    let (body, body_permit) = match body_bytes_held(state, req, RECOMMEND_BODY).await {
        Ok(body) => body,
        Err(error) => return body_error(error, || bad(format!("a body of at most {RECOMMEND_BODY} bytes"))),
    };
    let request: crate::recommend::Request = match parse_body(&body) {
        Ok(request) => request,
        Err(detail) => return bad(detail),
    };
    if let Err(detail) = request.check() {
        return bad(detail);
    }
    // Kept for `den-atlas replay` when `RECOMMEND_FIXTURES` names a directory: the body as sent, library and all.
    let raw: Option<serde_json::Value> = std::env::var("RECOMMEND_FIXTURES")
        .ok()
        .filter(|dir| !dir.is_empty())
        .and_then(|_| serde_json::from_slice(&body).ok());
    match rank(
        state,
        queries,
        config,
        request,
        raw,
        RankContext { rid: &rid, body_permit: Some(body_permit), runtime_snapshot: None },
    )
    .await
    {
        Ok((answer, timing)) => with_timing(
            json_response(answer.to_string(), StatusCode::OK),
            &format!("{timing}, total;dur={}", ms(started.elapsed())),
        ),
        Err(resp) => *resp,
    }
}

/// The billboard's scopes a `GET /recommend/<scope>.json` names, as the request each stands for: `home`, `movies`,
/// `series`, and `service/<id>`, one service's page. None of them carries a library, so an answer is the same for
/// everyone and a shared cache keeps it (a household's own taste is applied by its browser). A new kind of page
/// with a billboard is one more arm here.
fn scope_request(scope: &str) -> Option<serde_json::Value> {
    match scope {
        "home" | "movies" | "series" => Some(serde_json::json!({ "surface": scope })),
        _ => {
            let id: i64 = scope.strip_prefix("service/")?.parse().ok().filter(|id| *id > 0)?;
            Some(serde_json::json!({ "surface": "home", "service": { "id": id } }))
        }
    }
}

/// Slides one page of a `GET /recommend` holds; the next page is asked with `skip`. Large: a browser drops what its
/// household owns or hides and re-ranks the rest by its taste, so the first page must leave it plenty to choose from.
const BILLBOARD_PAGE: usize = 100;

/// `GET /recommend/<scope>.json?day=YYYY-MM-DD&skip=N[&fresh=1]` — the billboard for everyone (`scope_request`), ranked from
/// atlas's own lists as of that day: a page of slides and where the next starts (`next`, absent at the end). Kept by
/// a shared cache until the day is over, and served stale for a day after while it is asked again; `day` is in the
/// address so each day is its own answer. Off (404) unless `INDEX_QUERIES` is set, like the POST.
async fn handle_recommend_get(
    method: &Method,
    headers: &axum::http::HeaderMap,
    state: &Arc<AppState>,
    config: Config,
    scope: &str,
    query: &str,
) -> Response {
    let started = Instant::now();
    let Some(queries) = state.index.as_ref() else {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    };
    let Some(mut body) = scope_request(scope) else {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    };
    let param = |name: &str| query_param(query, name);
    let today = crate::recommend::today();
    let date = param("day").unwrap_or_else(|| crate::tmdb::civil(today.floor() as i64));
    let start = format!("{date}T00:00:00Z");
    let Some(day) = crate::recommend::parse_now(&start) else {
        return json_response(
            r#"{"error":"bad_request","detail":"day is YYYY-MM-DD"}"#,
            StatusCode::BAD_REQUEST,
        );
    };
    let skip: usize = param("skip").and_then(|s| s.parse().ok()).unwrap_or(0);
    // `fresh=1`: only new titles (`Request::fresh`), kept apart from the billboard without it.
    let fresh = param("fresh").is_some_and(|v| v == "1");
    let maturity = match crate::maturity::Policy::from_query(query) {
        Ok(policy) => policy,
        Err(detail) => {
            return json_response(
                serde_json::json!({ "error": "bad_request", "detail": detail }).to_string(),
                StatusCode::BAD_REQUEST,
            )
        }
    };
    // Ranked once per scope and day, every slide atlas will give (`MAX_SLIDES`), and kept: each page, and each
    // shared-cache edge that has not seen it yet, is a slice of that, and every page is from the same ranking.
    let mut key = if fresh { format!("{scope}|{date}|fresh") } else { format!("{scope}|{date}") };
    if let Some(identity) = maturity.cache_identity() {
        key.push('|');
        key.push_str(&identity);
    }
    let runtime_snapshot = (maturity.restricted() && state.maturity_providers.applies_to(maturity.region))
        .then(|| state.maturity_providers.snapshot());
    if let Some(snapshot) = &runtime_snapshot {
        key.push_str(&format!("|maturity:{}", snapshot.generation()));
    }
    let kept = billboards().lock().ok().and_then(|kept| kept.get(&key).cloned());
    let (answer, timing) = match kept {
        Some(answer) => (answer, "kept;dur=0".to_owned()),
        None => {
            body["now"] = serde_json::json!(start);
            body["limit"] = serde_json::json!(crate::recommend::MAX_SLIDES);
            if maturity.restricted() {
                if let Some(maximum_age) = maturity.maximum_age {
                    body["maximumAge"] = serde_json::json!(maximum_age);
                }
                body["unknownRatings"] = serde_json::json!(match maturity.unknown_ratings {
                    crate::maturity::UnknownRatings::Allow => "allow",
                    crate::maturity::UnknownRatings::Block => "block",
                });
            }
            if let Some(region) = maturity.region {
                body["region"] = serde_json::json!(region.as_str());
            }
            if let Some(kid_audience) = maturity.kid_audience {
                body["kidAudience"] = serde_json::json!(kid_audience.as_str());
            }
            if fresh {
                body["fresh"] = serde_json::json!(true);
            }
            let Ok(request) = serde_json::from_value::<crate::recommend::Request>(body) else {
                return json_response(r#"{"error":"recommend_failed"}"#, StatusCode::INTERNAL_SERVER_ERROR);
            };
            let (answer, timing) = match rank(
                state,
                queries,
                config,
                request,
                None,
                RankContext { rid: "", body_permit: None, runtime_snapshot },
            )
            .await
            {
                Ok(ranked) => ranked,
                Err(resp) => return *resp,
            };
            let answer = Arc::new(answer);
            if let Ok(mut kept) = billboards().lock() {
                if kept.len() >= KEPT_BILLBOARDS {
                    kept.clear();
                }
                kept.insert(key, Arc::clone(&answer));
            }
            (answer, timing)
        }
    };
    let all = answer["slides"].as_array().map(Vec::as_slice).unwrap_or_default();
    let page: Vec<&serde_json::Value> = all.iter().skip(skip).take(BILLBOARD_PAGE).collect();
    let next = (skip + page.len() < all.len()).then_some(skip + page.len());
    let body = serde_json::json!({
        "version": answer["version"],
        "scorer": answer["scorer"],
        "datasetVersion": answer["datasetVersion"],
        "day": date,
        "slides": page,
        "next": next,
    });
    // Until the day is over in a shared cache (at least a minute, for an answer asked at 23:59:59), then served stale
    // for a day while it is asked again: a day's first visitor after midnight is answered from yesterday's at once.
    let left = ((day + 1.0 - today) * 86_400.0).max(60.0) as u64;
    let cache_control = format!("public, max-age=300, s-maxage={left}, stale-while-revalidate=86400");
    let resp = serve_json_for_policy(
        method,
        headers,
        body.to_string(),
        &cache_control,
        None,
        maturity,
        maturity.restricted() && state.maturity_providers.applies_to(maturity.region),
    )
    .await;
    with_timing(resp, &format!("{timing}, total;dur={}", ms(started.elapsed())))
}

/// Billboards `GET /recommend` has ranked, by scope and day. A handful of scopes a day; cleared whole past this.
const KEPT_BILLBOARDS: usize = 64;

fn billboards() -> &'static std::sync::Mutex<std::collections::HashMap<String, Arc<serde_json::Value>>> {
    static KEPT: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<serde_json::Value>>>,
    > = std::sync::OnceLock::new();
    KEPT.get_or_init(Default::default)
}

type LibraryKey = (den_index::MediaType, u32);
type LibraryEmbedTask = (LibraryKey, String, String);

/// Every valid memo hit contributes to this request; only the next bounded set of misses costs upstream work.
/// The persisted key contains title identity and the hint digest, never the hint prose itself.
fn library_embedding_plan(
    memo: &crate::cache::EmbedMemo,
    space: &str,
    dims: usize,
    requests: Vec<(LibraryKey, String)>,
) -> (std::collections::HashMap<LibraryKey, Vec<i8>>, Vec<LibraryEmbedTask>) {
    let mut hits = std::collections::HashMap::new();
    let mut misses = Vec::new();
    for (title, text) in requests {
        let kind = match title.0 {
            den_index::MediaType::Movie => "movie",
            den_index::MediaType::Tv => "series",
        };
        let key = crate::cache::EmbedMemo::library_key(space, kind, title.1, &text);
        if let Some(vector) = memo.get(&key).filter(|vector| vector.len() == dims) {
            hits.insert(title, vector);
        } else if misses.len() < crate::recommend::MAX_LIBRARY_EMBEDS {
            misses.push((title, key, text));
        }
    }
    (hits, misses)
}

/// Rank `request` (`recommend::answer`): the answer and its `Server-Timing` parts, or the response that says why
/// not. `raw` is the body as sent, kept as a replay fixture where `RECOMMEND_FIXTURES` asks for them.
///
/// The error is the response the handler sends, once per request, so boxing it would only add an allocation.
#[allow(clippy::result_large_err)]
struct RankContext<'a> {
    rid: &'a str,
    body_permit: Option<crate::admission::Permit>,
    runtime_snapshot: Option<crate::maturity_providers::Snapshot>,
}

async fn rank(
    state: &Arc<AppState>,
    queries: &crate::queries::IndexQueries,
    config: Config,
    request: crate::recommend::Request,
    raw: Option<serde_json::Value>,
    context: RankContext<'_>,
) -> Result<(serde_json::Value, String), Box<Response>> {
    let RankContext { rid, body_permit, runtime_snapshot } = context;
    let rid = rid.to_owned();
    let (indexes, loaded_in) = match queries.get(|| warm_embed(state)).await {
        Ok(got) => got,
        Err(e) => {
            eprintln!("index load failed: {e}");
            return Err(Box::new(unavailable_response(r#"{"error":"index_unavailable"}"#, RELOAD_WAIT)));
        }
    };
    let maturity_snapshot =
        runtime_snapshot.map(|runtime| indexes.maturity_snapshot_from(request.maturity(), runtime));
    // Reserve the whole local recommendation job, not merely its final blocking closure. Building an embedding
    // plan and materialising cached catalogue lists also do synchronous work; letting an overload wave perform
    // those first made a nominal 100 ms admission refusal take seconds. Catalogue routes and catalogue refresh
    // have their own admission and remain outside this permit.
    let cpu_permit = match state.admission.cpu_permit().await {
        Ok(permit) => permit,
        Err(_) => return Err(Box::new(overloaded(crate::admission::Class::Cpu))),
    };
    // A POST's completed bytes remain charged to the body class across a cold index load and until the request
    // owns its next bounded stage. This prevents many near-limit bodies accumulating behind one lazy load.
    drop(body_permit);
    // Only titles absent from the plot index are embedded, from bounded transient client hints. A failed or
    // unconfigured embedder leaves the existing metadata-only fit intact rather than failing the billboard.
    let embedding = Instant::now();
    let (space, dims) = state
        .dataset
        .as_ref()
        .map(|dataset| (dataset.meta.semantic_query_space(), dataset.meta.dims as usize))
        .unwrap_or_default();
    let requests = crate::recommend::library_embedding_requests(&indexes, &request);
    let (mut library_embeddings, missing) =
        library_embedding_plan(&state.library_embed_memo, &space, dims, requests);
    if state.embed.as_ref().is_some_and(EmbedProxy::available) && !missing.is_empty() {
        let texts: Vec<_> = missing.iter().map(|(_, _, text)| text.clone()).collect();
        match embed_batch_upstream(state, &texts).await {
            Ok(vectors) if vectors.len() == missing.len() => {
                for ((title, memo_key, _), vector) in missing.into_iter().zip(vectors) {
                    if vector.len() != dims {
                        eprintln!("library title left unembedded: wrong vector width");
                        continue;
                    }
                    state.library_embed_memo.put(memo_key, vector.clone());
                    library_embeddings.insert(title, vector);
                }
            }
            Ok(_) => eprintln!("library titles left unembedded: wrong batch length"),
            Err(e) => eprintln!("library titles left unembedded: {e}"),
        }
    }
    let embedded = embedding.elapsed();
    let fixtures = std::env::var("RECOMMEND_FIXTURES").ok().filter(|dir| !dir.is_empty());
    let listing = Instant::now();
    let lists = crate::recommend::lists(state, &config, &request).await;
    let listed = listing.elapsed();
    let ranking = Instant::now();
    let version = state.dataset.as_ref().map(|ds| ds.meta.dataset_version.clone());
    // TMDB's export popularity, for the titles no client hint describes (`TITLE_SEARCH`).
    let export = state.titles.as_ref().and_then(|t| t.index());
    let log_identity = state.log_identity;
    // More Like This for each seed scans the vectors, so the ranking runs off the request threads.
    let ranked = crate::admission::Admission::run_cpu(cpu_permit, move || {
        let now = request
            .now
            .as_deref()
            .and_then(crate::recommend::parse_now)
            .unwrap_or_else(crate::recommend::today);
        let mut answer = match &maturity_snapshot {
            Some(maturity) => crate::recommend::answer_in(
                &indexes,
                export.as_deref(),
                &request,
                &lists,
                now,
                Some(&library_embeddings),
                maturity,
            ),
            None => crate::recommend::answer(
                &indexes,
                export.as_deref(),
                &request,
                &lists,
                now,
                Some(&library_embeddings),
            ),
        };
        // One decision line per answer — surface, pool/library counts, slide count, and the top
        // slides' dominant signals — throttled like every other per-request line in this file
        // (`util::log_throttled!`): the POST path ranks fresh for every household on every call, so
        // without a cap a caller hitting it hard turns this into the exact per-request amplifier
        // `log_due`'s doc comment warns about. The GET path is naturally rate-limited already — it
        // only reaches here on a cache miss, once per scope per day — so the cap costs it nothing.
        crate::util::log_throttled!(
            "{}{rid}",
            crate::recommend::summary(&indexes, &request, &answer, log_identity)
        );
        if let (Some(dir), Some(raw)) = (&fixtures, &raw) {
            crate::recommend::keep_fixture(std::path::Path::new(dir), raw, &lists, now);
        }
        answer["datasetVersion"] = serde_json::json!(version);
        answer
    })
    .await;
    let ranked = match ranked {
        Ok(ranked) => ranked,
        Err(crate::admission::RunError::Busy) => {
            return Err(Box::new(overloaded(crate::admission::Class::Cpu)))
        }
        Err(crate::admission::RunError::Failed(e)) => {
            eprintln!("recommend failed: {e}");
            return Err(Box::new(json_response(
                r#"{"error":"recommend_failed"}"#,
                StatusCode::INTERNAL_SERVER_ERROR,
            )));
        }
    };
    let load = loaded_in.map(|d| format!("load;dur={}, ", ms(d))).unwrap_or_default();
    Ok((
        ranked,
        format!(
            "{load}embed;dur={}, lists;dur={}, rank;dur={}",
            ms(embedded),
            ms(listed),
            ms(ranking.elapsed())
        ),
    ))
}

/// `POST /index/labels|score|suggest` — the questions that name many titles at once. JSON in, JSON out,
/// uncached. Off (404) unless `INDEX_QUERIES` is set; a malformed body is a 400.
async fn handle_index_post(state: &Arc<AppState>, rest: &str, req: Request) -> Response {
    let started = Instant::now();
    let question = rest.strip_suffix(".json").unwrap_or(rest);
    let (Some(queries), true) = (state.index.as_ref(), matches!(question, "labels" | "score" | "suggest"))
    else {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    };
    let (body, body_permit) = match body_bytes_held(state, req, 64 * 1024).await {
        Ok(body) => body,
        Err(error) => {
            return body_error(error, || json_response(r#"{"error":"bad_request"}"#, StatusCode::BAD_REQUEST))
        }
    };
    let (indexes, loaded_in) = match queries.get(|| warm_embed(state)).await {
        Ok(got) => got,
        Err(e) => {
            eprintln!("index load failed: {e}");
            return unavailable_response(r#"{"error":"index_unavailable"}"#, RELOAD_WAIT);
        }
    };
    let answer = if question == "labels" {
        answer_labels(&indexes, &body)
    } else {
        let question = question.to_owned();
        let cpu_permit = match state.admission.cpu_permit().await {
            Ok(permit) => permit,
            Err(_) => return overloaded(crate::admission::Class::Cpu),
        };
        drop(body_permit);
        match crate::admission::Admission::run_cpu(cpu_permit, move || match question.as_str() {
            "score" => answer_score(&indexes, &body),
            _ => answer_suggest(&indexes, &body),
        })
        .await
        {
            Ok(answer) => answer,
            Err(crate::admission::RunError::Busy) => return overloaded(crate::admission::Class::Cpu),
            Err(crate::admission::RunError::Failed(e)) => {
                eprintln!("index POST failed: {e}");
                return json_response(r#"{"error":"index_failed"}"#, StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    };
    let resp = match answer {
        Ok(value) => json_response(value.to_string(), StatusCode::OK),
        Err(detail) => json_response(
            serde_json::json!({ "error": "bad_request", "detail": detail }).to_string(),
            StatusCode::BAD_REQUEST,
        ),
    };
    let load = loaded_in.map(|d| format!("load;dur={}, ", ms(d))).unwrap_or_default();
    with_timing(resp, &format!("{load}total;dur={}", ms(started.elapsed())))
}

/// `/index/filter/<type>/…` (`filter.rs`), off the request threads: the body, its `Cache-Control`, the
/// canonical URL to name in `Content-Location` when the request spelled another, and whether a kind was
/// unavailable.
///
/// A request spelled any way but the canonical one is ANSWERED, not redirected — den-edge's relay drops a
/// redirect's `Location`, so a 308 there reads as an empty answer — but privately and briefly, so no shared
/// cache holds a second copy under a second key, and `Content-Location` names the one URL to ask next time.
/// A degraded answer (a kind this atlas should answer and cannot yet, through a failure at runtime) is kept
/// five minutes rather than an hour.
async fn filter_answer(
    state: &Arc<AppState>,
    indexes: Arc<crate::queries::Indexes>,
    scope: crate::filter::Scope,
    route: crate::filter::Route,
    request: crate::filter::Request,
    rest: &str,
    maturity: crate::maturity::Policy,
) -> Result<(String, &'static str, Option<String>, bool), crate::admission::RunError> {
    let export = state.titles.as_ref().and_then(|t| t.index());
    // The path is part of the key too: `counts` without `.json` answers, but as a second spelling.
    let segment = rest.rsplit('/').next().unwrap_or(rest);
    let canonical = request.canonical && segment.ends_with(".json");
    let location = (!canonical && maturity.cache_identity().is_none())
        .then(|| format!("{}.json{}", segment.strip_suffix(".json").unwrap_or(segment), request.query()));
    let (body, degraded) = state
        .admission
        .cpu(move || {
            let context = crate::filter::Context::new_with_policy(&indexes, scope, export, maturity);
            let (body, degraded) = match route {
                crate::filter::Route::Counts => context.counts(&request),
                crate::filter::Route::Titles => context.titles(&request),
                crate::filter::Route::Values(spec) => context.values(spec, &request),
                crate::filter::Route::People => context.people(&request),
                crate::filter::Route::PeopleCounts => context.people_counts(&request),
                crate::filter::Route::PeopleValues(kind) => context.people_values(kind, &request),
            };
            (body.to_string(), degraded)
        })
        .await?;
    let cache_control = if !canonical {
        "private, max-age=60"
    } else if degraded {
        "public, max-age=300"
    } else {
        DATASET_ANSWER
    };
    Ok((body, cache_control, location, degraded))
}

/// `/index/…` — TMDB ids only; the Den apps hydrate titles themselves. Off (404) unless `INDEX_QUERIES` is
/// set. The indexes load on the first query, and that answer's `Server-Timing` says how long it took.
async fn handle_index(
    method: &Method,
    headers: &axum::http::HeaderMap,
    rest: &str,
    query: &str,
    state: &Arc<AppState>,
) -> Response {
    let started = Instant::now();
    let not_found = || json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    let Some(queries) = state.index.as_ref() else { return not_found() };
    let Some(question) = IndexQuestion::parse(rest.strip_suffix(".json").unwrap_or(rest)) else {
        return not_found();
    };
    let maturity = match crate::maturity::Policy::from_query(query) {
        Ok(policy) => policy,
        Err(detail) => {
            return json_response(
                serde_json::json!({ "error": "bad_request", "detail": detail }).to_string(),
                StatusCode::BAD_REQUEST,
            )
        }
    };
    let filter = match &question {
        IndexQuestion::Filter { scope, route } => {
            let filter_query = query
                .split('&')
                .filter(|part| {
                    !part.starts_with("maximumAge=")
                        && !part.starts_with("unknownRatings=")
                        && !part.starts_with("region=")
                        && !part.starts_with("kidAudience=")
                })
                .collect::<Vec<_>>()
                .join("&");
            match crate::filter::Request::parse(*route, *scope, &filter_query) {
                Ok(request) => Some((*scope, *route, request)),
                Err(detail) => {
                    return json_response(
                        serde_json::json!({ "error": "bad_request", "detail": detail }).to_string(),
                        StatusCode::BAD_REQUEST,
                    )
                }
            }
        }
        _ => None,
    };
    // A search's whole text goes to den-embed at once, while the indexes are got — and loaded, after an idle
    // spell — so a cold den-embed loads its model alongside them, not after (`query_answer`).
    let early = match (&question, &state.embed) {
        (IndexQuestion::Query, Some(_)) => {
            let whole = crate::search::normalized(&query_text(query, "q"));
            (whole.chars().count() >= 2).then(|| {
                let state = Arc::clone(state);
                tokio::spawn(async move { embed_query(&state, &whole).await })
            })
        }
        _ => None,
    };
    // A search's early embed already wakes den-embed.
    let (indexes, loaded_in) = match queries
        .get(|| {
            if early.is_none() {
                warm_embed(state)
            }
        })
        .await
    {
        Ok(got) => got,
        Err(e) => {
            eprintln!("index load failed: {e}");
            return unavailable_response(r#"{"error":"index_unavailable"}"#, RELOAD_WAIT);
        }
    };
    if let Some((scope, route, request)) = filter {
        let answer = filter_answer(state, indexes, scope, route, request, rest, maturity).await;
        let load = loaded_in.map(|d| format!("load;dur={}, ", ms(d))).unwrap_or_default();
        return match answer {
            Ok((body, cache_control, location, degraded)) => {
                let mut resp = serve_json_for_policy(
                    method,
                    headers,
                    body,
                    cache_control,
                    None,
                    maturity,
                    maturity.restricted() && state.maturity_providers.applies_to(maturity.region),
                )
                .await;
                if let Some(location) = location.and_then(|l| header::HeaderValue::from_str(&l).ok()) {
                    resp.headers_mut().insert(header::CONTENT_LOCATION, location);
                }
                if degraded {
                    resp.headers_mut()
                        .insert(DEGRADED, header::HeaderValue::from_static("filter_kinds_unavailable"));
                }
                with_timing(resp, &format!("{load}total;dur={}", ms(started.elapsed())))
            }
            Err(crate::admission::RunError::Busy) => overloaded(crate::admission::Class::Cpu),
            Err(crate::admission::RunError::Failed(e)) => {
                eprintln!("filter answer failed: {e}");
                json_response(r#"{"error":"index_failed"}"#, StatusCode::INTERNAL_SERVER_ERROR)
            }
        };
    }
    // An answer is the dataset's — and, for search, den-embed's vector for the text, which is fixed for the
    // dataset's model — so it changes when the dataset does, at most once a day, and its ETag with it
    // (`DATASET_ANSWER`). A search that should have been ranked through den-embed and wasn't is the exception:
    // it stays short, so the ranked answer replaces it once den-embed is back.
    let long = DATASET_ANSWER;
    let mut cache_control = long;
    let mut unembedded = |missed: bool| {
        if missed {
            cache_control = "public, max-age=300";
        }
    };
    // A row on a field it cannot serve is refused, naming the route that does, rather than answered empty.
    if let IndexQuestion::Plot { media_type } = &question {
        let constraints = row_constraints(query);
        if let Some(field) = crate::plotrows::unserved_field(&indexes, &constraints) {
            let kind = if *media_type == den_index::MediaType::Tv { "series" } else { "movie" };
            return json_response(
                serde_json::json!({
                    "error": "unknown_field",
                    "field": field,
                    "detail": "a row is built on moods, subgenres and plot facets; for facts use the filter",
                    "filter": format!("/index/filter/{kind}/titles.json"),
                })
                .to_string(),
                StatusCode::BAD_REQUEST,
            );
        }
    }
    let mut phases = String::new();
    let runtime_dependent = maturity.restricted() || matches!(&question, IndexQuestion::Title { .. });
    let body = match question {
        IndexQuestion::Search => match search_answer(state, Arc::clone(&indexes), query, maturity).await {
            Ok(body) => body,
            Err(crate::admission::RunError::Busy) => return overloaded(crate::admission::Class::Cpu),
            Err(crate::admission::RunError::Failed(e)) => {
                eprintln!("semantic search unavailable: {e}");
                return unavailable_response(r#"{"error":"embed_unavailable"}"#, RELOAD_WAIT);
            }
        },
        IndexQuestion::Facets => match facets_answer(state, Arc::clone(&indexes), query, maturity).await {
            Ok((body, unranked)) => {
                unembedded(unranked);
                body
            }
            Err(crate::admission::RunError::Busy) => return overloaded(crate::admission::Class::Cpu),
            Err(crate::admission::RunError::Failed(e)) => {
                eprintln!("facet search failed: {e}");
                return json_response(r#"{"error":"search_failed"}"#, StatusCode::INTERNAL_SERVER_ERROR);
            }
        },
        IndexQuestion::Query => match query_answer(state, Arc::clone(&indexes), query, early, maturity).await
        {
            Ok((body, timing, missed)) => {
                unembedded(missed);
                phases = format!("{timing}, ");
                body
            }
            Err(crate::admission::RunError::Busy) => return overloaded(crate::admission::Class::Cpu),
            Err(crate::admission::RunError::Failed(e)) => {
                eprintln!("search failed: {e}");
                return json_response(r#"{"error":"search_failed"}"#, StatusCode::INTERNAL_SERVER_ERROR);
            }
        },
        // The dataset alone, but tens of milliseconds of work for a row or a scan: off the request threads.
        question => {
            let cpu_heavy = question.cpu_heavy();
            let titles = state.titles.as_ref().and_then(|t| t.index());
            let (indexes, query) = (Arc::clone(&indexes), query.to_owned());
            let answer = move || question.answer(&indexes, titles.as_deref(), &query, maturity);
            let answered = if cpu_heavy {
                state.admission.cpu(answer).await
            } else {
                tokio::task::spawn_blocking(answer)
                    .await
                    .map_err(|error| crate::admission::RunError::Failed(error.to_string()))
            };
            match answered {
                Ok(body) => body,
                Err(crate::admission::RunError::Busy) => return overloaded(crate::admission::Class::Cpu),
                Err(crate::admission::RunError::Failed(e)) => {
                    eprintln!("index answer failed: {e}");
                    return json_response(r#"{"error":"index_failed"}"#, StatusCode::INTERNAL_SERVER_ERROR);
                }
            }
        }
    };
    let load = loaded_in.map(|d| format!("load;dur={}, ", ms(d))).unwrap_or_default();
    let resp = serve_json_for_policy(
        method,
        headers,
        body,
        cache_control,
        None,
        maturity,
        runtime_dependent && state.maturity_providers.applies_to(maturity.region),
    )
    .await;
    with_timing(resp, &format!("{load}{phases}total;dur={}", ms(started.elapsed())))
}

/// Apply maturity policy to a cached catalog body before `page_of` cuts the page. Entries without a
/// usable TMDB identity are unknown, which is intentionally blocked by the default Kid policy.
fn filter_catalog_maturity(
    body: &str,
    type_: &str,
    state: &AppState,
    maturity: crate::maturity::Policy,
) -> String {
    if !maturity.restricted() {
        return body.to_owned();
    }
    let Some(dataset) = state.dataset.as_ref() else {
        // A missing store has neither a defensible age nor affirmative audience-intent evidence.
        // Restricted discovery therefore fails closed, including an audience-only Kid request.
        return r#"{"metas":[]}"#.to_owned();
    };
    let media_type = if type_ == "series" { den_index::MediaType::Tv } else { den_index::MediaType::Movie };
    let empty = || r#"{"metas":[]}"#.to_owned();
    let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(body) else { return empty() };
    let Some(metas) = parsed.get_mut("metas").and_then(serde_json::Value::as_array_mut) else {
        return empty();
    };
    let runtime = state.maturity_providers.snapshot();
    metas.retain(|meta| {
        let id =
            meta.get("moviedb_id").and_then(serde_json::Value::as_u64).and_then(|id| u32::try_from(id).ok());
        maturity.allows_title_with(
            || {
                id.and_then(|id| {
                    dataset
                        .mapped
                        .minimum_age(media_type, id)
                        .into_iter()
                        .chain(state.maturity_providers.minimum_age_in(
                            &runtime,
                            (media_type, id),
                            maturity.region,
                        ))
                        .max()
                })
            },
            |band| id.is_some_and(|id| dataset.mapped.kid_audience_relevant(media_type, id, band)),
        )
    });
    parsed.to_string()
}

/// `GET /catalog/{movie|series}/den-titles/search={q}.json` — fuzzy title search, answered from memory.
/// Until the first index lands it answers empty with `X-Den-Degraded: title_index_building`; with
/// `TITLE_SEARCH` off the catalog doesn't exist.
async fn handle_title_search(
    method: &Method,
    headers: &axum::http::HeaderMap,
    type_: &str,
    extra: &str,
    state: &Arc<AppState>,
    maturity: crate::maturity::Policy,
) -> Response {
    let started = Instant::now();
    let media_type = match type_ {
        "movie" => den_titlesearch::MediaType::Movie,
        "series" => den_titlesearch::MediaType::Tv,
        _ => return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND),
    };
    let Some(search) = state.titles.as_ref() else {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    };
    let Some(index) = search.index() else {
        let mut resp = serve_json(method, headers, r#"{"metas":[]}"#.to_owned(), "no-store", None).await;
        resp.headers_mut().insert(DEGRADED, header::HeaderValue::from_static("title_index_building"));
        return resp;
    };
    let query = extra_value(extra, "search").map(|q| percent_decode(&q)).unwrap_or_default();
    let store = state.dataset.as_ref().map(|dataset| &dataset.mapped);
    let kind = if media_type == den_titlesearch::MediaType::Tv {
        den_index::MediaType::Tv
    } else {
        den_index::MediaType::Movie
    };
    let runtime = state.maturity_providers.snapshot();
    let body = titles::metas_json_with(
        &index,
        &query,
        media_type,
        |id| {
            maturity.allows_title_with(
                || {
                    store
                        .and_then(|store| store.minimum_age(kind, id))
                        .into_iter()
                        .chain(state.maturity_providers.minimum_age_in(&runtime, (kind, id), maturity.region))
                        .max()
                },
                |band| store.is_some_and(|store| store.kid_audience_relevant(kind, id, band)),
            )
        },
        |id| store.and_then(|store| store.imdb_id(kind, id)),
    );
    let searched = started.elapsed();
    let resp = serve_json_for_policy(
        method,
        headers,
        body,
        DATASET_ANSWER,
        None,
        maturity,
        maturity.restricted() && state.maturity_providers.applies_to(maturity.region),
    )
    .await;
    with_timing(resp, &format!("titles;dur={}, total;dur={}", ms(searched), ms(started.elapsed())))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hundred_unindexed_library_titles_fill_in_four_bounded_requests() {
        let memo = crate::cache::EmbedMemo::new(std::time::Duration::MAX, 1_000);
        let original: Vec<_> = (0..100)
            .map(|id| ((den_index::MediaType::Movie, id), format!("Title {id}\nPlot {id}")))
            .collect();
        for load in 0..4 {
            let (hits, misses) = library_embedding_plan(&memo, "test-space", 4, original.clone());
            assert!(misses.len() <= crate::recommend::MAX_LIBRARY_EMBEDS);
            let covered = hits.len() + misses.len();
            assert_eq!(covered, ((load + 1) * crate::recommend::MAX_LIBRARY_EMBEDS).min(100));
            for (_, key, _) in misses {
                memo.put(key, vec![1, 2, 3, 4]);
            }
        }
        let (hits, misses) = library_embedding_plan(&memo, "test-space", 4, original.clone());
        assert_eq!(hits.len(), 100);
        assert!(misses.is_empty(), "a warm library still queued upstream embeds");

        let mut changed = original;
        changed[40].1.push_str(" changed");
        let (hits, misses) = library_embedding_plan(&memo, "test-space", 4, changed);
        assert_eq!(hits.len(), 99);
        assert_eq!(misses.len(), 1, "changed text did not re-embed exactly its title");
    }

    /// The request log must not keep an install's config segment or anything from the query.
    #[test]
    fn a_logged_path_hides_the_install_config_and_the_query() {
        let p = |s: &str| loggable_path(&s.parse::<axum::http::Uri>().unwrap());
        assert_eq!(p("/US_nfx-mxx/catalog/movie/jw-nfx.json?x=1"), "/<config>/catalog/movie/jw-nfx.json");
        assert_eq!(p("/auto_nfx/manifest.json"), "/<config>/manifest.json");
        assert_eq!(p("/auto_nfx"), "/<config>");
        assert_eq!(p("/labels.json?v=abc&token=s3cret"), "/labels.json");
        assert_eq!(p("/health"), "/health");
        // Not a config (no valid region), so the router treats it as a path and so does the log.
        assert_eq!(p("/zz9_nfx/manifest.json"), "/zz9_nfx/manifest.json");
    }

    fn rid_of(value: &str) -> Option<String> {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-request-id", axum::http::HeaderValue::from_str(value).unwrap());
        request_id(&h)
    }

    #[test]
    fn a_request_line_carries_the_callers_request_id() {
        let line = request_line(
            &Method::GET,
            "/<config>/catalog/movie/jw-nfx.json",
            200,
            12,
            Some("a1b2c3d4"),
            None,
        );
        assert_eq!(line, "GET /<config>/catalog/movie/jw-nfx.json 200 12ms rid=a1b2c3d4");
        assert_eq!(rid_of("a1b2-c3_d4").as_deref(), Some("a1b2-c3_d4"));
    }

    #[test]
    fn a_request_line_without_an_id_is_unchanged() {
        assert_eq!(request_line(&Method::HEAD, "/health", 200, 0, None, None), "HEAD /health 200 0ms");
        assert_eq!(request_id(&axum::http::HeaderMap::new()), None);
    }

    /// A degraded answer's reason lands on the line that actually carried it — not just in `/health`,
    /// timed separately against whatever request happened to be degraded.
    #[test]
    fn a_degraded_answer_s_reason_is_appended_after_the_request_id() {
        let line = request_line(
            &Method::GET,
            "/<config>/catalog/movie/jw-nfx.json",
            200,
            12,
            None,
            Some("stale_catalog"),
        );
        assert_eq!(line, "GET /<config>/catalog/movie/jw-nfx.json 200 12ms degraded=stale_catalog");

        let with_rid = request_line(
            &Method::GET,
            "/index/filter/movie/counts.json",
            200,
            8,
            Some("a1b2c3d4"),
            Some("filter_kinds_unavailable"),
        );
        assert_eq!(
            with_rid,
            "GET /index/filter/movie/counts.json 200 8ms rid=a1b2c3d4 degraded=filter_kinds_unavailable"
        );

        assert_eq!(
            request_line(&Method::GET, "/manifest.json", 200, 1, None, None),
            "GET /manifest.json 200 1ms",
            "a normal answer carries neither field"
        );
    }

    /// The id comes off the network and lands in a log line: nothing may split the line, forge a second
    /// field, or grow it without bound. A value with nothing usable is no id at all.
    #[test]
    fn a_hostile_request_id_is_sanitized_and_truncated() {
        assert_eq!(rid_of("ab cd\tef rid=x").as_deref(), Some("abcdefridx"));
        assert_eq!(rid_of(&"z".repeat(100)).as_deref(), Some("z".repeat(32).as_str()));
        assert_eq!(rid_of("!!! ;;; "), None);
    }

    /// The proxy passes the id on, so den-embed's line for the query can be matched to this one.
    #[tokio::test]
    async fn the_embed_proxy_forwards_the_request_id() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 16 * 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = r#"{"vector":[],"dims":0,"model":"m"}"#;
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let state = Arc::new(AppState {
            embed: Some(crate::EmbedProxy {
                transport: crate::EmbedTransport::Remote {
                    client: reqwest::Client::new(),
                    base: format!("http://{addr}"),
                },
                inflight: Arc::new(tokio::sync::Semaphore::new(1)),
                readiness: Arc::new(std::sync::Mutex::new(crate::EmbedReadiness::Ready)),
            }),
            ..AppState::for_test(None)
        });
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/embed")
            .header("x-request-id", "q7-search_1 junk")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"text":"heist"}"#))
            .unwrap();
        let resp = handle(State(state), req).await;
        assert_eq!(resp.status(), 200);
        let upstream_head = rx.await.unwrap().to_ascii_lowercase();
        assert!(upstream_head.contains("x-request-id: q7-search_1junk\r\n"), "{upstream_head}");
    }

    #[test]
    fn health_ok_when_dataset_loaded_and_fresh() {
        assert_eq!(health_body(true, true, false, false, false, false, false, false), r#"{"status":"ok"}"#);
    }

    #[test]
    fn health_stale_catalog_when_last_refresh_failed() {
        let body = health_body(true, false, false, false, false, false, false, false);
        assert!(body.contains(r#""status":"degraded""#));
        assert!(body.contains(r#""reason":"stale_catalog""#));
    }

    /// Facts that don't read leave every route answering, from labels and facets alone, so nothing but this says
    /// recommendations and search have lost them.
    #[test]
    fn health_reports_facts_that_did_not_read() {
        let body = health_body(true, true, false, true, false, false, false, false);
        assert!(body.contains(r#""reason":"facts_unusable""#), "{body}");
        // It ranks below every catalog and dataset state.
        assert!(health_body(true, true, true, true, false, false, false, false)
            .contains(r#""reason":"catalog_schema_suspect""#));
        assert!(health_body(false, true, false, true, false, false, false, false)
            .contains(r#""reason":"dataset_unavailable""#));
    }

    /// A partial schema break is a SUCCESSFUL refresh by every other measure — the row is short but
    /// non-empty, so it caches as complete and `fresh()` stays true. Without this state the only
    /// trace was a line on stderr that nothing reads.
    #[test]
    fn health_reports_a_suspected_schema_break() {
        let body = health_body(true, true, true, false, false, false, false, false);
        assert!(body.contains(r#""status":"degraded""#), "{body}");
        assert!(body.contains(r#""reason":"catalog_schema_suspect""#), "{body}");
        // It ranks BELOW the two that mean rows are missing entirely.
        assert!(health_body(true, false, true, false, false, false, false, false)
            .contains(r#""reason":"stale_catalog""#));
        assert!(health_body(false, true, true, false, false, false, false, false)
            .contains(r#""reason":"dataset_unavailable""#));
    }

    #[test]
    fn health_dataset_unavailable_when_dataset_missing() {
        // Dataset-unavailable outranks stale: even with a fresh catalog, no dataset is the reported reason.
        let body = health_body(false, true, false, false, false, false, false, false);
        assert!(body.contains(r#""reason":"dataset_unavailable""#));
        // …and it still takes precedence when the catalog is also stale (the more severe condition wins).
        assert!(health_body(false, false, true, false, false, false, false, false)
            .contains(r#""reason":"dataset_unavailable""#));
    }

    /// The descriptor used to embed absolute blob URLs built from the request's own forwarded
    /// host/scheme, so it named those headers in `Vary` or a shared cache handed one requester's
    /// chosen origin to everyone. It points at nothing now, so the body is the same for every
    /// requester and a `Vary` on it would split a cache for no reason.
    #[tokio::test]
    async fn the_descriptor_is_the_same_for_every_requester() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;

        let dir = std::env::temp_dir().join(format!("den-atlas-desc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        store_in(&dir);
        std::fs::write(
            dir.join("dataset.meta.json"),
            br#"{"datasetVersion":"t","taxonomyVersion":"t","embeddingModel":"m","dims":2,
                 "quantization":"int8","storeFile":"s.store"}"#,
        )
        .unwrap();
        let ds = crate::dataset::Dataset::load(&dir).expect("fixture dataset must load");

        let state = Arc::new(AppState::for_test(Some(ds)));
        let ask = |host: &'static str| {
            let req = HttpRequest::builder()
                .uri("/dataset.json")
                .header("x-forwarded-host", host)
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap();
            handle(State(Arc::clone(&state)), req)
        };
        let mine = ask("atlas.example").await;
        assert_eq!(mine.status(), 200);
        assert!(mine.headers().get("vary").is_none(), "the descriptor still varies on the request");
        let mine = body_of(mine).await;
        assert!(!mine.contains("atlas.example"), "the descriptor still embeds the request origin: {mine}");
        assert_eq!(body_of(ask("someone.else").await).await, mine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A one-title store, so a `Dataset::load` in a route test has the artifact a dataset needs. The
    /// tests it serves are about the manifest and the descriptor, not about what is in the store.
    fn store_in(dir: &std::path::Path) {
        std::fs::create_dir_all(dir).unwrap();
        let title = crate::store::fixture::Title {
            media: 0,
            tmdb_id: 1,
            plot: vec![0, 0],
            premise: vec![0, 0],
            ..crate::store::fixture::Title::default()
        };
        crate::store::fixture::write(&dir.join("s.store"), "v9", 2, &[title], &[]);
    }

    /// A loadable dataset for a route test. The old manifest shape, sidecar declarations and all:
    /// those keys are no longer read, and a release that still carries them must still serve.
    fn fixture(dir: &std::path::Path) -> crate::dataset::Dataset {
        store_in(dir);
        std::fs::write(
            dir.join("dataset.meta.json"),
            br#"{"datasetVersion":"v9","taxonomyVersion":"t","embeddingModel":"m","dims":2,
                 "quantization":"int8","storeFile":"s.store",
                 "labelsFile":"labels.json","labelsBytes":6,"labelsSha256":"a",
                 "vectorsFile":"vectors.bin","vectorsBytes":8,"vectorsSha256":"b",
                 "metadataFile":"meta.json","metadataBytes":2,"metadataSha256":"c",
                 "facetsFile":"facets.bin","facetsBytes":6,"facetsSha256":"d",
                 "premiseEmbeddingModel":"pm","premiseDims":2,"premiseCount":1,
                 "premiseLabelsFile":"premise-labels.json","premiseLabelsBytes":7,"premiseLabelsSha256":"e",
                 "premiseVectorsFile":"premise-vectors.bin","premiseVectorsBytes":8,"premiseVectorsSha256":"f"}"#,
        )
        .unwrap();
        crate::dataset::Dataset::load(dir).expect("fixture dataset must load")
    }

    async fn get(state: &Arc<AppState>, uri: &str) -> axum::response::Response {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        handle(State(Arc::clone(state)), HttpRequest::builder().uri(uri).body(Body::empty()).unwrap()).await
    }

    async fn body_of(resp: axum::response::Response) -> String {
        let b = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        String::from_utf8_lossy(&b).into_owned()
    }

    fn admission_value(state: &AppState, class: crate::admission::Class) -> crate::admission::Snapshot {
        state.admission.snapshots().into_iter().find(|snapshot| snapshot.class == class).unwrap()
    }

    async fn wait_for_admission(
        state: &AppState,
        class: crate::admission::Class,
        active: usize,
        queued: usize,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let snapshot = admission_value(state, class);
                if snapshot.active == active && snapshot.queued == queued {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    /// Chunked producers have no `Content-Length`, so the actual stream cap and the body-work gate both have
    /// to hold. Only one body is accumulated, one waits without being polled, and the next is explicitly busy.
    #[tokio::test]
    async fn slow_chunked_bodies_are_bounded_before_aggregation() {
        use axum::http::Request as HttpRequest;
        use std::convert::Infallible;
        use tokio_stream::wrappers::ReceiverStream;

        let mut state = AppState::for_test(None);
        state.admission = crate::admission::Admission::new(1, 1, 1, 1, std::time::Duration::from_secs(5));
        let state = Arc::new(state);
        let stream = || {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(2);
            let request = HttpRequest::builder()
                .method("POST")
                .uri("/recommend")
                .body(Body::from_stream(ReceiverStream::new(rx)))
                .unwrap();
            (tx, request)
        };
        let (first_tx, first) = stream();
        let first_read = tokio::spawn({
            let state = Arc::clone(&state);
            async move { body_bytes(&state, first, 8).await }
        });
        wait_for_admission(&state, crate::admission::Class::Body, 1, 0).await;

        let (second_tx, second) = stream();
        let second_read = tokio::spawn({
            let state = Arc::clone(&state);
            async move { body_bytes(&state, second, 8).await }
        });
        wait_for_admission(&state, crate::admission::Class::Body, 1, 1).await;

        let third =
            HttpRequest::builder().method("POST").uri("/recommend").body(Body::from("third")).unwrap();
        assert!(matches!(body_bytes(&state, third, 8).await, Err(BodyRead::Busy)));

        first_tx.send(Ok(Bytes::from_static(b"near"))).await.unwrap();
        first_tx.send(Ok(Bytes::from_static(b"limit"))).await.unwrap();
        drop(first_tx);
        assert!(matches!(first_read.await.unwrap(), Err(BodyRead::TooLarge)));

        second_tx.send(Ok(Bytes::from_static(b"chunked"))).await.unwrap();
        drop(second_tx);
        assert_eq!(second_read.await.unwrap().unwrap(), Bytes::from_static(b"chunked"));
        let snapshot = admission_value(&state, crate::admission::Class::Body);
        assert_eq!((snapshot.active, snapshot.queued, snapshot.refused), (0, 0, 1));
    }

    /// A producer that stops mid-body cannot own one of the few aggregation slots forever.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_body_times_out_and_releases_its_slot() {
        use axum::http::Request as HttpRequest;
        use std::convert::Infallible;
        use tokio_stream::wrappers::ReceiverStream;

        let mut state = AppState::for_test(None);
        state.admission = crate::admission::Admission::new(1, 1, 1, 1, std::time::Duration::from_secs(5));
        let state = Arc::new(state);
        let (_sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(1);
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/recommend")
            .body(Body::from_stream(ReceiverStream::new(receiver)))
            .unwrap();
        let reading = tokio::spawn({
            let state = Arc::clone(&state);
            async move { body_bytes_held(&state, request, 8).await }
        });
        wait_for_admission(&state, crate::admission::Class::Body, 1, 0).await;

        tokio::time::advance(BODY_READ_TIMEOUT + std::time::Duration::from_millis(1)).await;
        assert!(matches!(reading.await.unwrap(), Err(BodyRead::TimedOut)));
        let snapshot = admission_value(&state, crate::admission::Class::Body);
        assert_eq!((snapshot.active, snapshot.queued, snapshot.completed), (0, 0, 1));
        let response = body_error(BodyRead::TimedOut, || unreachable!());
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert!(body_of(response).await.contains(r#""error":"body_timeout""#));
    }

    /// `/embed` keeps this permit while its completed bytes wait for one of the proxy's own slots. Therefore
    /// fast producers cannot turn the proxy semaphore into an unbounded queue of already-buffered bodies.
    #[tokio::test]
    async fn completed_embed_bodies_remain_bounded_ahead_of_the_proxy() {
        use axum::http::Request as HttpRequest;

        let mut state = AppState::for_test(None);
        state.admission = crate::admission::Admission::new(1, 1, 1, 1, std::time::Duration::from_secs(5));
        let state = Arc::new(state);
        let request = |body: &'static str| {
            HttpRequest::builder().method("POST").uri("/embed").body(Body::from(body)).unwrap()
        };
        let (first, first_permit) = body_bytes_held(&state, request("first"), 64).await.unwrap();
        assert_eq!(first, Bytes::from_static(b"first"));

        let second = tokio::spawn({
            let state = Arc::clone(&state);
            async move { body_bytes_held(&state, request("second"), 64).await }
        });
        wait_for_admission(&state, crate::admission::Class::Body, 1, 1).await;
        assert!(matches!(body_bytes_held(&state, request("third"), 64).await, Err(BodyRead::Busy)));

        drop(first_permit);
        let (second_body, second_permit) = second.await.unwrap().unwrap();
        assert_eq!(second_body, Bytes::from_static(b"second"));
        drop(second_permit);
    }

    /// A completed body stays charged while the first index question performs its lazy single-flight load.
    /// Therefore a wave cannot park one near-limit byte buffer per request behind that one cold load.
    #[tokio::test]
    async fn completed_index_bodies_remain_bounded_during_a_cold_load() {
        let dir = std::env::temp_dir().join(format!("den-atlas-admission-cold-index-{}", std::process::id()));
        let dataset = crate::queries::write_fixture(&dir);
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let index = Arc::new(
            crate::queries::IndexQueries::new(&dataset)
                .with_load_latch(Arc::clone(&started), Arc::clone(&release)),
        );
        let mut state = AppState::for_test(Some(dataset));
        state.index = Some(index);
        state.admission = crate::admission::Admission::new(1, 1, 1, 1, std::time::Duration::from_secs(5));
        let state = Arc::new(state);

        let first = tokio::spawn({
            let state = Arc::clone(&state);
            async move { post(&state, "/index/labels.json", r#"{"titles":[]}"#).await }
        });
        started.notified().await;
        wait_for_admission(&state, crate::admission::Class::Body, 1, 0).await;
        let second = tokio::spawn({
            let state = Arc::clone(&state);
            async move { post(&state, "/index/labels.json", r#"{"titles":[]}"#).await }
        });
        wait_for_admission(&state, crate::admission::Class::Body, 1, 1).await;

        let third = post(&state, "/index/labels.json", r#"{"titles":[]}"#).await;
        assert_eq!(third.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(body_of(third).await.contains(r#""class":"body""#));
        release.notify_one();
        assert_eq!(first.await.unwrap().status(), StatusCode::OK);
        assert_eq!(second.await.unwrap().status(), StatusCode::OK);
        let snapshot = admission_value(&state, crate::admission::Class::Body);
        assert_eq!((snapshot.active, snapshot.queued, snapshot.refused), (0, 0, 1));
    }

    #[tokio::test]
    async fn an_oversized_content_length_is_refused_before_body_admission() {
        use axum::http::Request as HttpRequest;
        let mut state = AppState::for_test(None);
        state.admission = crate::admission::Admission::new(1, 0, 1, 0, std::time::Duration::from_secs(1));
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/recommend")
            .header(header::CONTENT_LENGTH, "9")
            .body(Body::from("ignored"))
            .unwrap();
        assert!(matches!(body_bytes(&state, request, 8).await, Err(BodyRead::TooLarge)));
        let snapshot = admission_value(&state, crate::admission::Class::Body);
        assert_eq!((snapshot.active, snapshot.completed), (0, 0));
    }

    #[tokio::test]
    async fn overload_is_an_explicit_json_503_with_a_retry_hint() {
        let response = overloaded(crate::admission::Class::Cpu);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = body_of(response).await;
        assert!(body.contains(r#""error":"overloaded""#), "{body}");
        assert!(body.contains(r#""class":"cpu""#), "{body}");
    }

    /// Cloudflare may serve a dataset answer stale while atlas is down only through `CDN-Cache-Control`: beside
    /// `s-maxage` it ignores `stale-if-error`. A Kid's provider-shaped answer and anything not public get none.
    #[test]
    fn a_shared_lifetime_becomes_cloudflares_own_with_stale_if_error() {
        assert_eq!(
            edge_policy(DATASET_ANSWER).as_deref(),
            Some("max-age=2592000, stale-while-revalidate=86400, stale-if-error=604800")
        );
        assert_eq!(
            edge_policy("public, max-age=300, s-maxage=600").as_deref(),
            Some("max-age=600, stale-if-error=604800")
        );
        assert_eq!(edge_policy(RUNTIME_PROVIDER_ANSWER), None);
        assert_eq!(edge_policy(runtime_provider_cache_control(DATASET_ANSWER, true)), None);
        assert_eq!(edge_policy("private, max-age=300, s-maxage=600"), None);
        assert_eq!(edge_policy("public, max-age=300"), None, "no shared lifetime of its own");
        assert_eq!(edge_policy("no-store"), None);
    }

    fn title_state() -> Arc<AppState> {
        use den_titlesearch::{MediaType, TitleIndex, TitleRecord};
        let index = TitleIndex::build(vec![TitleRecord {
            tmdb_id: 603,
            media_type: MediaType::Movie,
            title: "The Matrix".into(),
            popularity: 80.0,
        }]);
        Arc::new(AppState {
            titles: Some(Arc::new(crate::titles::TitleSearch::with_index(index))),
            ..AppState::for_test(None)
        })
    }

    /// Title search answers from the index — typos and an encoded query included — per type, and the
    /// manifest declares it.
    #[tokio::test]
    async fn title_search_answers_from_the_index() {
        let state = title_state();
        let hit = get(&state, "/catalog/movie/den-titles/search=the%20matrx.json").await;
        assert_eq!(hit.headers()["cache-control"], DATASET_ANSWER);
        assert_eq!(
            hit.headers()["cdn-cache-control"],
            "max-age=2592000, stale-while-revalidate=86400, stale-if-error=604800"
        );
        let hit = body_of(hit).await;
        assert!(hit.contains(r#""id":"tmdb:603""#), "{hit}");
        let kid =
            body_of(get(&state, "/catalog/movie/den-titles/search=the%20matrx.json?maximumAge=12").await)
                .await;
        assert_eq!(kid, r#"{"metas":[]}"#, "unknown ages fail closed");
        let allowed = body_of(
            get(
                &state,
                "/catalog/movie/den-titles/search=the%20matrx.json?maximumAge=12&unknownRatings=allow",
            )
            .await,
        )
        .await;
        assert!(allowed.contains(r#""id":"tmdb:603""#), "{allowed}");
        let fi =
            get(&state, "/catalog/movie/den-titles/search=the%20matrx.json?maximumAge=12&region=FI").await;
        let se =
            get(&state, "/catalog/movie/den-titles/search=the%20matrx.json?maximumAge=12&region=SE").await;
        assert_ne!(
            fi.headers()[header::ETAG],
            se.headers()[header::ETAG],
            "equal empty pages still keep explicit region out of the validator identity"
        );
        assert_eq!(
            get(&state, "/catalog/movie/den-titles/search=matrix.json?maximumAge=19").await.status(),
            StatusCode::BAD_REQUEST
        );
        let other_type =
            body_of(get(&state, "/catalog/series/den-titles/search=the%20matrix.json").await).await;
        assert_eq!(other_type, r#"{"metas":[]}"#);
        let manifest = body_of(get(&state, "/manifest.json").await).await;
        assert!(manifest.contains(r#""id":"den-titles""#), "{manifest}");
    }

    /// Off by default: no catalog in the manifest, and the route is a 404 like any unknown catalog.
    #[tokio::test]
    async fn title_search_is_off_unless_configured() {
        let state = Arc::new(AppState::for_test(None));
        assert_eq!(get(&state, "/catalog/movie/den-titles/search=x.json").await.status(), 404);
        assert!(!body_of(get(&state, "/manifest.json").await).await.contains("den-titles"));
    }

    /// Before the first build lands the answer is empty and says why, and it isn't cached.
    #[tokio::test]
    async fn title_search_says_it_is_building_before_the_first_index() {
        let search = crate::titles::TitleSearch::new("http://127.0.0.1:9/").unwrap();
        let state = Arc::new(AppState { titles: Some(Arc::new(search)), ..AppState::for_test(None) });
        let resp = get(&state, "/catalog/movie/den-titles/search=matrix.json").await;
        assert_eq!(resp.headers().get(DEGRADED).unwrap(), "title_index_building");
        assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(body_of(resp).await, r#"{"metas":[]}"#);
    }

    /// A three-title store for the Stremio meta tests: a film with every credit and an IMDb id, an animated series
    /// that ended, and a film with no IMDb id. `source` serves the provider rows; `export` is the title search's.
    fn meta_state(
        name: &str,
        source: Option<Arc<dyn crate::justwatch::TrendingSource>>,
        export: Option<den_titlesearch::TitleIndex>,
    ) -> Arc<AppState> {
        use crate::store::fixture::{Entity, Title};
        const D2015: i32 = 16436;
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let titles = [
            Title {
                media: 0,
                tmdb_id: 1,
                primary_genre: "Drama",
                plot: vec![100, 0, 0],
                card: Some(("One", Some("/1.jpg"), Some(1985))),
                votes: 100,
                imdb: Some("tt0000001"),
                genres: vec![80, 18],
                makers: vec![1, 5],
                directors: vec![1],
                writers: vec![5],
                cast: vec![2, 3],
                runtime: 95,
                ..Title::default()
            },
            Title {
                media: 0,
                tmdb_id: 2,
                primary_genre: "Comedy",
                plot: vec![0, 0, 100],
                card: Some(("Two", None, Some(1995))),
                votes: 50,
                ..Title::default()
            },
            Title {
                media: 1,
                tmdb_id: 4,
                primary_genre: "Comedy",
                animated: true,
                plot: vec![0, 100, 0],
                card: Some(("Four", None, Some(2010))),
                votes: 300,
                imdb: Some("tt0000004"),
                ended: Some((D2015, 2)),
                makers: vec![7],
                creators: vec![7],
                ..Title::default()
            },
        ];
        let entities = [
            Entity { qid: 1, name: "A Director", ..Entity::default() },
            Entity { qid: 2, name: "Lead Actor", ..Entity::default() },
            Entity { qid: 3, name: "Second Lead", ..Entity::default() },
            Entity { qid: 5, name: "A Writer", ..Entity::default() },
            Entity { qid: 7, name: "A Creator", ..Entity::default() },
        ];
        crate::store::fixture::write(&dir.join("s.store"), "v1", 3, &titles, &entities);
        std::fs::write(
            dir.join("dataset.meta.json"),
            br#"{"datasetVersion":"v1","taxonomyVersion":"t","embeddingModel":"m","dims":3,
                 "quantization":"int8","storeFile":"s.store"}"#,
        )
        .unwrap();
        let ds = crate::dataset::Dataset::load(&dir).expect("meta fixture dataset");
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        let base = match source {
            Some(source) => AppState::for_test_with_source(source),
            None => AppState::for_test(None),
        };
        Arc::new(AppState {
            dataset: Some(ds),
            index: Some(index),
            titles: export.map(|export| Arc::new(crate::titles::TitleSearch::with_index(export))),
            ..base
        })
    }

    fn json_of(body: &str) -> serde_json::Value {
        serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"))
    }

    /// A film the store holds, by its IMDb id: its card's name and year, the labels' genre then the facts', each
    /// credit under its own heading, and nothing of TMDB's — no poster and no prose.
    #[tokio::test]
    async fn a_meta_is_the_store_description_of_a_title() {
        let state = meta_state("den-atlas-meta-film", None, None);
        let resp = get(&state, "/meta/movie/tt0000001.json").await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["cache-control"], DATASET_ANSWER);
        let meta = json_of(&body_of(resp).await)["meta"].clone();
        assert_eq!(meta["id"], "tt0000001");
        assert_eq!(meta["type"], "movie");
        assert_eq!(meta["name"], "One");
        assert_eq!(meta["releaseInfo"], "1985");
        assert_eq!(meta["genres"], serde_json::json!(["Drama", "Crime"]));
        assert_eq!(meta["runtime"], "95 min");
        assert_eq!(meta["imdb_id"], "tt0000001");
        assert_eq!(meta["moviedb_id"], 1);
        let links: Vec<(String, String)> = meta["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| (l["category"].as_str().unwrap().to_owned(), l["name"].as_str().unwrap().to_owned()))
            .collect();
        let want = [
            ("Genres", "Drama"),
            ("Genres", "Crime"),
            ("Directors", "A Director"),
            ("Writers", "A Writer"),
            ("Cast", "Lead Actor"),
            ("Cast", "Second Lead"),
        ];
        assert_eq!(links, want.map(|(c, n)| (c.to_owned(), n.to_owned())));
        assert_eq!(meta["links"][2]["url"], "stremio:///search?search=A%20Director");
        for absent in ["poster", "background", "logo", "description", "behaviorHints"] {
            assert!(meta.get(absent).is_none(), "{absent} in {meta}");
        }
    }

    /// A `tmdb:` id opens the same title, encoded or not; its streams are still asked for by the IMDb id. A series
    /// gets its years and its creators; a title of the other type, or one the store does not hold, is a 404.
    #[tokio::test]
    async fn a_meta_answers_tmdb_ids_series_and_misses() {
        let state = meta_state("den-atlas-meta-ids", None, None);
        for path in ["/meta/movie/tmdb:1.json", "/meta/movie/tmdb%3A1.json"] {
            let resp = get(&state, path).await;
            assert_eq!(resp.status(), 200, "{path}");
            let meta = json_of(&body_of(resp).await)["meta"].clone();
            assert_eq!(meta["id"], "tmdb:1", "the id is echoed as asked");
            assert_eq!(meta["name"], "One");
            assert_eq!(meta["behaviorHints"]["defaultVideoId"], "tt0000001");
        }
        let series =
            json_of(&body_of(get(&state, "/meta/series/tt0000004.json").await).await)["meta"].clone();
        assert_eq!(series["type"], "series");
        assert_eq!(series["releaseInfo"], "2010–2015");
        assert_eq!(series["genres"], serde_json::json!(["Comedy", "Animation"]));
        assert!(series["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["category"] == "Creators" && l["name"] == "A Creator"));
        assert!(series.get("behaviorHints").is_none(), "a series has no default video");
        let unlinked = json_of(&body_of(get(&state, "/meta/movie/tmdb:2.json").await).await)["meta"].clone();
        assert_eq!(unlinked["name"], "Two");
        assert!(unlinked.get("imdb_id").is_none() && unlinked.get("behaviorHints").is_none());
        for path in [
            "/meta/movie/tt0000004.json",
            "/meta/series/tt0000001.json",
            "/meta/movie/tt0999999.json",
            "/meta/movie/tmdb:999.json",
            "/meta/movie/kitsu:1.json",
            "/meta/anime/tt0000001.json",
            "/meta/movie/tt0000001",
        ] {
            assert_eq!(get(&state, path).await.status(), 404, "{path}");
        }
    }

    /// A title the search lists by `tmdb:` that the store does not hold opens with the name the search showed.
    #[tokio::test]
    async fn a_meta_for_a_title_outside_the_store_is_its_search_name() {
        use den_titlesearch::{MediaType, TitleIndex, TitleRecord};
        let export = TitleIndex::build(vec![TitleRecord {
            tmdb_id: 999,
            media_type: MediaType::Movie,
            title: "Export Only".into(),
            popularity: 1.0,
        }]);
        let state = meta_state("den-atlas-meta-export", None, Some(export));
        let meta = json_of(&body_of(get(&state, "/meta/movie/tmdb:999.json").await).await)["meta"].clone();
        assert_eq!(
            meta,
            serde_json::json!({ "id": "tmdb:999", "type": "movie", "name": "Export Only",
                                              "moviedb_id": 999 })
        );
        assert_eq!(get(&state, "/meta/series/tmdb:999.json").await.status(), 404);
        // Search lists a stored title by its IMDb id and the rest by `tmdb:`, and every id it lists opens.
        let listed =
            json_of(&body_of(get(&state, "/catalog/movie/den-titles/search=export.json").await).await);
        assert_eq!(listed["metas"][0]["id"], "tmdb:999");
    }

    /// Wikidata's name answers a `tmdb:` id the store has a name but no card for (den-spec's fixture names movie 3).
    #[tokio::test]
    async fn a_meta_without_a_card_takes_wikidatas_name() {
        let Some(state) = franchise_state("den-atlas-meta-wikidata", false) else { return };
        let meta = json_of(&body_of(get(&state, "/meta/movie/tmdb:3.json").await).await)["meta"].clone();
        assert_eq!(meta["name"], "Delta");
        assert_eq!(meta["releaseInfo"], "2001");
    }

    /// The provider rows filter by a stock client's `genre` pick, by any genre the labels or the facts give a
    /// title, before the page is cut; a row asked for without one is unchanged.
    #[tokio::test]
    async fn a_provider_row_filters_by_genre() {
        use crate::justwatch::{ObjectType, TrendingItem};
        struct Row;
        #[async_trait::async_trait]
        impl crate::justwatch::TrendingSource for Row {
            async fn popular(
                &self,
                _: &str,
                _: ObjectType,
                _: &str,
                _: &str,
            ) -> Result<Vec<TrendingItem>, ()> {
                let item = |imdb: &str, moviedb: Option<i64>, rank: usize| TrendingItem {
                    imdb: imdb.to_owned(),
                    moviedb,
                    title: imdb.to_owned(),
                    rank,
                    rating: None,
                    year: None,
                    at: None,
                };
                Ok(vec![
                    item("tt0000001", Some(1), 0),
                    item("tt0000002", Some(2), 1),
                    item("tt0000003", None, 2),
                    item("tt0000009", Some(9), 3),
                ])
            }
            async fn new_titles(&self, _: &str, _: ObjectType, _: &str) -> Result<Vec<TrendingItem>, ()> {
                Ok(Vec::new())
            }
            async fn packages(&self, _: &str) -> Result<Vec<(i64, String)>, ()> {
                Ok(vec![(8, "nfx".to_owned())])
            }
        }
        let state = meta_state("den-atlas-meta-genre", Some(Arc::new(Row)), None);
        let ids = |body: String| -> Vec<String> {
            json_of(&body)["metas"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let all = ids(body_of(get(&state, "/catalog/movie/jw-nfx.json").await).await);
        assert_eq!(all, ["tt0000001", "tt0000002", "tt0000003", "tt0000009"]);
        let drama = ids(body_of(get(&state, "/catalog/movie/jw-nfx/genre=Drama.json").await).await);
        assert_eq!(drama, ["tt0000001"]);
        // Crime is the facts' genre, not the labels'.
        let crime = ids(body_of(get(&state, "/catalog/movie/jw-nfx/genre=Crime.json").await).await);
        assert_eq!(crime, ["tt0000001"]);
        let comedy = ids(body_of(get(&state, "/catalog/movie/jw-nfx/genre=Comedy&skip=0.json").await).await);
        assert_eq!(comedy, ["tt0000002"]);
        let paged = ids(body_of(get(&state, "/catalog/movie/jw-nfx/genre=Comedy&skip=1.json").await).await);
        assert!(paged.is_empty(), "the page is cut after the genre: {paged:?}");
        let spaced =
            ids(body_of(get(&state, "/catalog/movie/jw-nfx/genre=Science%20Fiction.json").await).await);
        assert!(spaced.is_empty());
        let unknown = ids(body_of(get(&state, "/catalog/movie/jw-nfx/genre=Nope.json").await).await);
        assert!(unknown.is_empty());
    }

    /// What the manifest declares is what is served: every declared resource answers, every id a catalog lists
    /// opens through the meta it declares, and every prefix it names is one that meta answers.
    #[tokio::test]
    async fn the_manifest_declares_what_is_served() {
        use den_titlesearch::{MediaType, TitleIndex, TitleRecord};
        let export = TitleIndex::build(vec![
            TitleRecord { tmdb_id: 1, media_type: MediaType::Movie, title: "One".into(), popularity: 9.0 },
            TitleRecord {
                tmdb_id: 999,
                media_type: MediaType::Movie,
                title: "One More".into(),
                popularity: 1.0,
            },
        ]);
        let state = meta_state("den-atlas-meta-manifest", None, Some(export));
        let manifest = json_of(&body_of(get(&state, "/manifest.json").await).await);
        let resources: Vec<&str> =
            manifest["resources"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        assert_eq!(resources, ["dataset", "catalog", "meta"]);
        let prefixes: Vec<&str> =
            manifest["idPrefixes"].as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect();
        assert_eq!(prefixes, ["tt", "tmdb:"]);
        assert_eq!(get(&state, "/dataset.json").await.status(), 200);
        // Each prefix is answered by the meta resource.
        for path in ["/meta/movie/tt0000001.json", "/meta/movie/tmdb:999.json"] {
            assert_eq!(get(&state, path).await.status(), 200, "{path}");
        }
        // Every id the search catalog lists carries a declared prefix and opens.
        let listed = json_of(&body_of(get(&state, "/catalog/movie/den-titles/search=one.json").await).await);
        let metas = listed["metas"].as_array().unwrap();
        assert_eq!(metas.len(), 2);
        for meta in metas {
            let id = meta["id"].as_str().unwrap();
            assert!(prefixes.iter().any(|p| id.starts_with(p)), "{id} has no declared prefix");
            let resp = get(&state, &format!("/meta/movie/{id}.json")).await;
            assert_eq!(resp.status(), 200, "{id} does not open");
        }
        assert_eq!(metas[0]["id"], "tt0000001", "a stored title is listed by its IMDb id");
        assert_eq!(metas[0]["moviedb_id"], 1, "and keeps the TMDB id the Den apps read");
        // Without the indexes or title search nothing answers a meta, and none is declared.
        let bare = Arc::new(AppState::for_test(None));
        let manifest = json_of(&body_of(get(&bare, "/manifest.json").await).await);
        assert_eq!(manifest["resources"], serde_json::json!(["dataset", "catalog"]));
        assert_eq!(manifest["idPrefixes"], serde_json::json!(["tt"]));
        assert_eq!(get(&bare, "/meta/movie/tt0000001.json").await.status(), 404);
    }

    fn index_state(name: &str) -> Arc<AppState> {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let ds = crate::queries::write_fixture(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        Arc::new(AppState { index: Some(index), ..AppState::for_test(Some(ds)) })
    }

    #[tokio::test]
    async fn a_heavy_index_route_refuses_explicitly_while_static_index_metadata_stays_available() {
        let mut state = index_state("den-atlas-admission-index");
        Arc::get_mut(&mut state).unwrap().admission =
            crate::admission::Admission::new(1, 0, 1, 0, std::time::Duration::from_millis(10));
        let gate = state.admission.gate(crate::admission::Class::Cpu);
        let _held = crate::admission::Gate::acquire(&gate).await.unwrap();

        let busy = get(&state, "/index/similar/movie/1.json").await;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.headers()[header::RETRY_AFTER], "1");
        assert!(body_of(busy).await.contains(r#""class":"cpu""#));
        assert_eq!(get(&state, "/index/taxonomy.json").await.status(), StatusCode::OK);
    }

    /// Recommendation reserves its local-work slot before asking for the catalogue lists it will rank. Otherwise
    /// every request in an overload wave can still perform synchronous list materialisation before discovering
    /// that the final rank is full, and the nominal short refusal takes seconds.
    #[tokio::test]
    async fn recommendation_refuses_before_its_catalogue_lookup() {
        let dir = std::env::temp_dir().join(format!("den-atlas-admission-recommend-{}", std::process::id()));
        let dataset = crate::queries::write_fixture(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&dataset));
        let mut state =
            AppState::for_test_with_source(Arc::new(SlowSource { dwell: std::time::Duration::from_secs(1) }));
        state.dataset = Some(dataset);
        state.index = Some(index);
        state.admission = crate::admission::Admission::new(1, 0, 1, 0, std::time::Duration::from_secs(1));
        let state = Arc::new(state);
        let cpu_gate = state.admission.gate(crate::admission::Class::Cpu);
        let _held = crate::admission::Gate::acquire(&cpu_gate).await.unwrap();

        let started = Instant::now();
        let busy = post(&state, "/recommend", r#"{"surface":"movies"}"#).await;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(body_of(busy).await.contains(r#""class":"cpu""#));
        assert!(started.elapsed() < std::time::Duration::from_millis(250));
    }

    fn maturity_index_state(name: &str) -> Arc<AppState> {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let ds = crate::queries::write_fixture_maturity(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        Arc::new(AppState { index: Some(index), ..AppState::for_test(Some(ds)) })
    }

    fn maturity_bounds_state(name: &str) -> Arc<AppState> {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let ds = crate::queries::write_fixture_maturity_fan_bounds(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        Arc::new(AppState { index: Some(index), ..AppState::for_test(Some(ds)) })
    }

    /// Region is explicit policy identity, never inferred from server/install state. Canonical spellings share an
    /// ETag, different regions do not, and a request with no policy keeps the historical body-only ETag exactly.
    #[tokio::test]
    async fn maturity_policy_and_region_scope_etags_without_changing_the_legacy_answer() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;

        let state = maturity_index_state("den-atlas-maturity-etags");
        let path = "/index/taxonomy.json";
        let legacy = get(&state, path).await;
        let legacy_etag = legacy.headers()[header::ETAG].to_str().unwrap().to_owned();
        let legacy_body = body_of(legacy).await;
        assert_eq!(legacy_etag, format!("\"{}\"", fnv1a(&legacy_body)));

        let fi_lower = get(&state, &format!("{path}?maximumAge=12&region=fi")).await;
        let fi_lower_etag = fi_lower.headers()[header::ETAG].clone();
        assert_eq!(
            fi_lower.headers()[POLICY],
            "maturity:v2;maximumAge=12;unknownRatings=block;region=FI;kidAudience=-"
        );
        assert_eq!(body_of(fi_lower).await, legacy_body);
        let fi_canonical = get(&state, &format!("{path}?region=FI&unknownRatings=block&maximumAge=12")).await;
        assert_eq!(fi_canonical.headers()[header::ETAG], fi_lower_etag);
        let se = get(&state, &format!("{path}?maximumAge=12&region=SE")).await;
        assert_ne!(se.headers()[header::ETAG], fi_lower_etag);
        let cross_region = HttpRequest::builder()
            .uri(format!("{path}?maximumAge=12&region=SE"))
            .header(header::IF_NONE_MATCH, fi_lower_etag)
            .body(Body::empty())
            .unwrap();
        assert_eq!(handle(State(Arc::clone(&state)), cross_region).await.status(), StatusCode::OK);
        assert_eq!(get(&state, &format!("{path}?region=fin")).await.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn runtime_provider_cache_ttl_changes_only_answers_the_provider_can_change() {
        assert_eq!(
            runtime_provider_cache_control(DATASET_ANSWER, false),
            DATASET_ANSWER,
            "an unrestricted taxonomy or row stays on the release-purged dataset TTL"
        );
        assert_eq!(
            runtime_provider_cache_control(DATASET_ANSWER, true),
            "public, max-age=300, s-maxage=300, stale-while-revalidate=300"
        );
        assert_eq!(
            runtime_provider_cache_control("private, max-age=300, stale-while-revalidate=86400", true),
            "private, max-age=300"
        );
    }

    /// Eligibility is applied to the full ordered row before either limit or pagination. The fixture's first
    /// ranked title is age 18; a ceiling of 13 must replenish the page with the next two eligible titles.
    #[tokio::test]
    async fn maturity_filter_replenishes_before_row_pagination_and_exposes_public_minimum_age() {
        let state = maturity_index_state("den-atlas-maturity-page");
        let row = get(&state, "/index/rows/movie/subgenre/Heist.json?maximumAge=13&region=FI&limit=2").await;
        let row: serde_json::Value = serde_json::from_str(&body_of(row).await).unwrap();
        assert_eq!(row["ids"], serde_json::json!([2, 3]));
        assert_eq!(row["total"], 2);

        let known = get(&state, "/index/title/movie/2.json").await;
        let known: serde_json::Value = serde_json::from_str(&body_of(known).await).unwrap();
        assert_eq!(known["minimumAge"], 7);
        assert_eq!(
            known["maturityRatings"],
            serde_json::json!([{
                "authority": "KAVI", "authorityId": "kavi", "rating": "K-7",
                "normalizedAge": 7, "assessed": "2026-09-01", "runtimeMinutes": 130,
                "format": "theatrical"
            }])
        );
        let unknown = get(&state, "/index/title/series/4.json").await;
        let unknown: serde_json::Value = serde_json::from_str(&body_of(unknown).await).unwrap();
        assert!(unknown.get("minimumAge").is_some());
        assert!(unknown["minimumAge"].is_null());
        assert_eq!(unknown["maturityRatings"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn kid_discovery_requires_audience_intent_but_direct_details_do_not() {
        let state = maturity_index_state("den-atlas-kid-audience");
        let child =
            get(&state, "/index/rows/movie/subgenre/Heist.json?maximumAge=13&kidAudience=child&limit=10")
                .await;
        let child: serde_json::Value = serde_json::from_str(&body_of(child).await).unwrap();
        assert_eq!(child["ids"], serde_json::json!([3]));

        let older = get(
            &state,
            "/index/rows/movie/subgenre/Heist.json?maximumAge=13&kidAudience=child-or-teen&limit=10",
        )
        .await;
        let older: serde_json::Value = serde_json::from_str(&body_of(older).await).unwrap();
        assert_eq!(older["ids"], serde_json::json!([3]), "made for teens does not lift the veto on 2");

        let detail = get(&state, "/index/title/movie/2.json?maximumAge=13&kidAudience=child").await;
        let detail: serde_json::Value = serde_json::from_str(&body_of(detail).await).unwrap();
        assert_eq!(detail["id"], 2);
        assert_eq!(detail["minimumAge"], 7);
        assert_eq!(detail["eligible"], false, "age 7, but vetoed: sexual content, not made for children");
        let owner = get(&state, "/index/title/movie/2.json?maximumAge=13").await;
        let owner: serde_json::Value = serde_json::from_str(&body_of(owner).await).unwrap();
        assert_eq!(owner["eligible"], true, "the veto is a Kid rule only");

        let detail = get(&state, "/index/title/movie/3.json?maximumAge=13&kidAudience=child").await;
        let detail: serde_json::Value = serde_json::from_str(&body_of(detail).await).unwrap();
        assert_eq!(detail["eligible"], true, "age 13, made for children");

        let detail = get(&state, "/index/title/movie/1.json?maximumAge=13&kidAudience=child").await;
        let detail: serde_json::Value = serde_json::from_str(&body_of(detail).await).unwrap();
        assert_eq!(detail["id"], 1, "the directly requested title remains available");
        assert_eq!(detail["eligible"], false, "its known age is above the ceiling");
        assert_eq!(
            detail["otherVersions"],
            serde_json::json!([{ "type": "movie", "id": 3, "kind": "remake" }]),
            "embedded discovery links apply the Kid policy"
        );
    }

    #[test]
    fn cached_catalogs_apply_the_same_age_and_audience_gates() {
        let state = maturity_index_state("den-atlas-kid-catalog");
        let body = serde_json::json!({
            "metas": [
                { "moviedb_id": 1 },
                { "moviedb_id": 2 },
                { "moviedb_id": 3 },
                { "moviedb_id": 4 }
            ]
        })
        .to_string();
        let policy = crate::maturity::Policy::from_query("maximumAge=13&kidAudience=child").unwrap();
        let filtered: serde_json::Value =
            serde_json::from_str(&filter_catalog_maturity(&body, "movie", &state, policy)).unwrap();
        assert_eq!(filtered["metas"], serde_json::json!([{ "moviedb_id": 3 }]));

        let policy = crate::maturity::Policy::from_query("kidAudience=child-or-teen").unwrap();
        let filtered: serde_json::Value =
            serde_json::from_str(&filter_catalog_maturity(&body, "movie", &state, policy)).unwrap();
        assert_eq!(filtered["metas"], serde_json::json!([{ "moviedb_id": 3 }]), "2 is vetoed for every Kid");

        for malformed in ["not json", r#"{"unexpected":[]}"#, r#"{"metas":{}}"#] {
            assert_eq!(
                filter_catalog_maturity(malformed, "movie", &state, policy),
                r#"{"metas":[]}"#,
                "restricted catalogs fail closed for {malformed}"
            );
        }
    }

    /// Every member-bearing GET route enforces the policy before its page is cut. The seed is deliberately
    /// adult, the series unrated, and the two middle movies eligible, so neither kind of ineligible member can
    /// leak and a two-item page must still fill from the eligible tail.
    #[tokio::test]
    async fn maturity_policy_covers_member_routes_and_precedes_discovery_bounds() {
        let state = maturity_index_state("den-atlas-maturity-member-routes");
        let policy = "maximumAge=13&unknownRatings=block&region=FI";
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let ids = |values: &serde_json::Value, field: &str| -> Vec<u32> {
            values[field]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_u64().or_else(|| value["id"].as_u64()))
                .map(|id| id as u32)
                .collect()
        };

        let franchise =
            json(body_of(get(&state, &format!("/index/franchise/movie/1.json?{policy}")).await).await);
        assert_eq!(ids(&franchise, "members"), [101, 2]);
        assert_eq!(franchise["total"], 2);
        let versions =
            json(body_of(get(&state, &format!("/index/versions/movie/1.json?{policy}")).await).await);
        assert_eq!(ids(&versions, "versions"), [3, 103]);
        assert_eq!(versions["total"], 2);

        let search =
            json(body_of(get(&state, &format!("/index/query.json?q=heist&limit=2&{policy}")).await).await);
        assert_eq!(ids(&search, "hits"), [2, 3], "eligible titles refill the bounded search lane");
        assert_eq!(search["total"], 4);

        for path in ["/index/similar/movie/1.json", "/index/suggest/movie/1.json"] {
            let answer = json(body_of(get(&state, &format!("{path}?limit=2&{policy}")).await).await);
            let returned = ids(&answer, "mixed");
            assert!(
                returned.iter().all(|id| [2, 3, 101, 102, 103, 104].contains(id)),
                "{path} leaked: {answer}"
            );
            let total = if path.contains("similar") { "mixedTotal" } else { "total" };
            assert!(answer[total].as_u64().unwrap_or_default() >= 2, "the fixture must exercise {path}");
            assert_eq!(returned.len(), answer[total].as_u64().unwrap_or_default().min(2) as usize);
        }

        let legacy = json(body_of(get(&state, "/index/franchise/movie/1.json").await).await);
        assert_eq!(ids(&legacy, "members"), [101, 2, 1], "no policy keeps the historical membership");
    }

    /// Policy plumbing must be free for ordinary traffic: even routes whose restricted form filters every
    /// candidate must not consult the age view when the effective policy allows every age. Exercise the
    /// actual handlers (including semantic embedding and recommendation), rather than calling predicates in
    /// isolation, so a newly added route-level lookup trips the shared store counter.
    #[tokio::test]
    async fn unrestricted_routes_never_consult_the_minimum_age_view() {
        use den_titlesearch::{MediaType as TitleMediaType, TitleIndex, TitleRecord};

        let dir = std::env::temp_dir()
            .join(format!("den-atlas-unrestricted-maturity-routes-{}", std::process::id()));
        let ds = crate::queries::write_fixture_maturity_fan_bounds(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        let titles = TitleIndex::build(vec![TitleRecord {
            tmdb_id: 1,
            media_type: TitleMediaType::Movie,
            title: "One".into(),
            popularity: 100.0,
        }]);
        let state = Arc::new(AppState {
            index: Some(index),
            embed: Some(fake_embed("[0,100,0]").await.0),
            titles: Some(Arc::new(crate::titles::TitleSearch::with_index(titles))),
            ..AppState::for_test(Some(ds))
        });
        let (indexes, _) = state.index.as_ref().unwrap().get(|| {}).await.unwrap();
        assert_eq!(indexes.minimum_age_accesses(), (1, 0));

        let routes = [
            "/index/neighbours/movie/1.json?k=10",
            "/index/search.json?q=campy+fun",
            "/index/query.json?q=heist&limit=10",
            "/index/rows/movie/subgenre/Heist.json?limit=10",
            "/index/row/movie.json?subgenre=Heist&limit=10",
            "/index/suggest/movie/1.json?limit=10",
            "/index/filter/movie/titles.json?sel=subgenre:Heist&limit=10",
            "/index/filter/movie/titles.json?sel=like:1&limit=10",
            "/index/filter/movie/titles.json?sel=fans:1&limit=10",
            "/index/franchise/movie/1.json",
            "/index/versions/movie/1.json",
            "/catalog/movie/den-titles/search=one.json",
        ];
        for route in routes {
            let response = get(&state, route).await;
            assert_eq!(response.status(), StatusCode::OK, "{route}");
        }
        let recommendation = r#"{"surface":"movies","now":"2026-09-12T00:00:00Z",
            "library":[{"type":"movie","id":1,"weight":1}],
            "candidates":[{"type":"movie","id":2,"rank":0,"of":10}]}"#;
        assert_eq!(post(&state, "/recommend", recommendation).await.status(), StatusCode::OK);

        // Explicit `allow` and a region-only policy are unrestricted too. Their result identity semantics
        // remain distinct where required, but neither may turn a no-filter request into an age scan.
        for suffix in ["unknownRatings=allow", "region=FI"] {
            for route in [
                "/index/neighbours/movie/1.json?k=10",
                "/index/query.json?q=heist&limit=10",
                "/index/similar/movie/1.json?limit=10",
                "/index/suggest/movie/1.json?limit=10",
                "/index/filter/movie/titles.json?sel=like:1&limit=10",
                "/index/filter/movie/titles.json?sel=fans:1&limit=10",
                "/index/franchise/movie/1.json",
                "/index/versions/movie/1.json",
            ] {
                let separator = if route.contains('?') { '&' } else { '?' };
                let response = get(&state, &format!("{route}{separator}{suffix}")).await;
                assert_eq!(response.status(), StatusCode::OK, "{route} {suffix}");
                let unrestricted = body_of(response).await;
                let legacy = body_of(get(&state, route).await).await;
                assert_eq!(unrestricted, legacy, "{route} {suffix} changed the legacy answer");
            }
        }
        assert_eq!(
            indexes.minimum_age_accesses(),
            (1, 0),
            "unrestricted routes must not consult a title age"
        );
    }

    /// More than 400 better-ranked adult/unknown films precede the eligible tail. Neighbours must cross its
    /// cap of 50, and filter `like`/`fans` must cross the similarity pool, rather than spend either bound first.
    /// Warming the legacy and other-region rows also proves those independently memoised answers stay isolated.
    #[tokio::test]
    async fn maturity_enters_neighbour_and_filter_candidate_discovery_before_bounds() {
        use den_index::MediaType::Movie;

        let state = maturity_bounds_state("den-atlas-maturity-candidate-bounds");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let title_ids = |answer: &serde_json::Value| -> Vec<u32> {
            answer["titles"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|title| title["id"].as_u64().map(|id| id as u32))
                .collect()
        };
        let policy = "maximumAge=13&unknownRatings=block&region=FI";

        // Loading validates the complete age view exactly once. Building an unrestricted filter context must
        // not walk it; the first ordinary route below would otherwise add one lookup per corpus row.
        let (indexes, _) = state.index.as_ref().unwrap().get(|| {}).await.unwrap();
        assert_eq!(indexes.minimum_age_accesses(), (1, 0));
        let legacy_filter = json(
            body_of(get(&state, "/index/filter/movie/titles.json?sel=subgenre:Heist&limit=10").await).await,
        );
        assert_eq!(legacy_filter["titles"].as_array().unwrap().len(), 10);
        assert_eq!(indexes.minimum_age_accesses(), (1, 0), "no-policy filtering must not scan maturity");

        let legacy_neighbours = json(body_of(get(&state, "/index/neighbours/movie/1.json?k=10").await).await);
        assert_eq!(legacy_neighbours["ids"].as_array().unwrap().len(), 10);
        assert!(legacy_neighbours["ids"].as_array().unwrap().iter().all(|id| {
            let id = id.as_u64().unwrap() as u32;
            (300..=709).contains(&id)
        }));

        let neighbours =
            json(body_of(get(&state, &format!("/index/neighbours/movie/1.json?k=10&{policy}")).await).await);
        let neighbour_ids: Vec<u32> =
            neighbours["ids"].as_array().unwrap().iter().map(|id| id.as_u64().unwrap() as u32).collect();
        assert_eq!(neighbour_ids.len(), 10, "eligible tail must refill the requested page");
        assert!(neighbour_ids.iter().all(|id| (710..=729).contains(id)), "leaked neighbour: {neighbours}");

        let legacy_suggest = json(body_of(get(&state, "/index/suggest/movie/1.json?limit=10").await).await);
        let mixed_ids = |answer: &serde_json::Value| -> Vec<u32> {
            answer["mixed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|title| title["id"].as_u64().map(|id| id as u32))
                .collect()
        };
        assert_eq!(
            mixed_ids(&legacy_suggest),
            (318..=327).collect::<Vec<_>>(),
            "no-policy direct suggest keeps its mixed curated row"
        );
        let restricted_suggest_response =
            get(&state, &format!("/index/suggest/movie/1.json?skip=10&limit=10&{policy}")).await;
        let suggest_fi_etag = restricted_suggest_response.headers()[header::ETAG].clone();
        let restricted_suggest = json(body_of(restricted_suggest_response).await);
        assert_eq!(
            mixed_ids(&restricted_suggest),
            (730..=739).rev().collect::<Vec<_>>(),
            "the second page must refill in the curated row's reverse order"
        );
        let suggest_se_response = get(
            &state,
            "/index/suggest/movie/1.json?skip=10&limit=10&maximumAge=13&unknownRatings=block&region=SE",
        )
        .await;
        assert_ne!(suggest_se_response.headers()[header::ETAG], suggest_fi_etag);
        assert_eq!(mixed_ids(&json(body_of(suggest_se_response).await)), mixed_ids(&restricted_suggest));

        for kind in ["like", "fans"] {
            let legacy_path = format!("/index/filter/movie/titles.json?sel={kind}:1&limit=10");
            let legacy = json(body_of(get(&state, &legacy_path).await).await);
            let legacy_ids = title_ids(&legacy);
            assert_eq!(legacy_ids.len(), 10, "no-policy {kind} keeps its full historical page");
            assert!(legacy_ids.iter().all(|id| (300..=709).contains(id)), "legacy {kind}: {legacy}");
            if kind == "fans" {
                assert_eq!(legacy_ids, (320..=329).collect::<Vec<_>>(), "no-policy typed curated row");
            }

            let fi_path = format!("{legacy_path}&skip=10&{policy}");
            let fi_response = get(&state, &fi_path).await;
            assert_eq!(fi_response.status(), StatusCode::OK, "{fi_path}");
            let fi_etag = fi_response.headers()[header::ETAG].clone();
            let fi = json(body_of(fi_response).await);
            let fi_ids = title_ids(&fi);
            assert_eq!(fi_ids.len(), 10, "eligible {kind} tail must refill the requested page: {fi}");
            assert!(
                fi_ids.iter().all(|id| !(300..=709).contains(id) && *id != 1),
                "blocked or unknown {kind} member leaked: {fi}"
            );
            if kind == "fans" {
                assert_eq!(
                    fi_ids,
                    mixed_ids(&restricted_suggest),
                    "filter fans must use the direct curated row"
                );
            }

            let se_path = format!("{legacy_path}&skip=10&maximumAge=13&unknownRatings=block&region=SE");
            let se_response = get(&state, &se_path).await;
            assert_eq!(se_response.status(), StatusCode::OK, "{se_path}");
            assert_ne!(se_response.headers()[header::ETAG], fi_etag, "region is cache identity");
            assert_eq!(
                title_ids(&json(body_of(se_response).await)),
                fi_ids,
                "region does not alter global ages"
            );
        }

        for query in [
            "",
            "maximumAge=13&unknownRatings=block&region=FI",
            "maximumAge=13&unknownRatings=block&region=SE",
        ] {
            let policy = crate::maturity::Policy::from_query(query).unwrap();
            assert_eq!(
                indexes.has_policy_memos((Movie, 1), false, policy),
                (true, true),
                "like and fans memos must both be policy/region scoped for {query:?}"
            );
        }
        for mix in [false, true] {
            for query in [
                "",
                "maximumAge=13&unknownRatings=block&region=FI",
                "maximumAge=13&unknownRatings=block&region=SE",
            ] {
                let policy = crate::maturity::Policy::from_query(query).unwrap();
                assert_eq!(indexes.has_policy_memos((Movie, 1), mix, policy), (true, true));
            }
        }
        assert_eq!(
            indexes.minimum_age_accesses().0,
            1,
            "candidate lookup must never revalidate the age column"
        );
    }

    /// Exercise the mapped store, label index, policy lookup, pagination, JSON boundary and HTTP handler —
    /// the actual discovery path, rather than timing a synthetic `Option<u8>` loop.
    #[tokio::test]
    async fn maturity_row_discovery_stays_within_a_route_level_bound() {
        let state = maturity_index_state("den-atlas-maturity-route-performance");
        let path = "/index/rows/movie/subgenre/Heist.json?maximumAge=13&unknownRatings=block&limit=2";
        let started = std::time::Instant::now();
        for _ in 0..500 {
            let response = get(&state, path).await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "500 mapped-store discovery requests took {:?}",
            started.elapsed()
        );
    }

    fn franchise_state(name: &str, playground: bool) -> Option<Arc<AppState>> {
        let fixture = crate::store::spec_fixture()?;
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(fixture, dir.join("s.store")).unwrap();
        std::fs::write(
            dir.join("dataset.meta.json"),
            br#"{"datasetVersion":"fixture","taxonomyVersion":"fixture","embeddingModel":"m","dims":1024,
                 "quantization":"int8","storeFile":"s.store"}"#,
        )
        .unwrap();
        let ds = crate::dataset::Dataset::load(&dir).expect("franchise fixture dataset");
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        Some(Arc::new(AppState { index: Some(index), playground, ..AppState::for_test(Some(ds)) }))
    }

    /// A title the store has no card for is still `indexed: false`, and carries Wikidata's name, year and
    /// original title where the store's `wd_name_*` sections name it. The names are for this route only:
    /// search does not find them.
    #[tokio::test]
    async fn an_unindexed_title_is_named_from_wikidata() {
        let Some(state) = franchise_state("den-atlas-wikidata-names", false) else { return };
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let named = json(body_of(get(&state, "/index/title/movie/3.json").await).await);
        assert_eq!(
            named,
            serde_json::json!({ "type": "movie", "id": 3, "indexed": false, "title": "Delta", "year": 2001,
                                "originalTitle": "Délta", "source": "wikidata", "minimumAge": null,
                                "maturityRatings": [], "eligible": true })
        );
        let bare = json(body_of(get(&state, "/index/title/series/11.json").await).await);
        assert_eq!(
            bare,
            serde_json::json!({ "type": "series", "id": 11, "indexed": false, "title": "Epsilon",
                                "source": "wikidata", "minimumAge": null, "maturityRatings": [],
                                "eligible": true })
        );
        let other_type = json(body_of(get(&state, "/index/title/series/3.json").await).await);
        assert_eq!(
            other_type,
            serde_json::json!({ "type": "series", "id": 3, "indexed": false, "minimumAge": null,
                                "maturityRatings": [], "eligible": true })
        );
        let carded = json(body_of(get(&state, "/index/title/movie/1.json").await).await);
        assert_eq!(carded["indexed"], true);
        assert!(carded.get("source").is_none(), "a store row is its own card: {carded}");
        let search = body_of(get(&state, "/index/query.json?q=delta").await).await;
        assert!(!search.contains("\"Delta\""), "search never finds a Wikidata name: {search}");
    }

    /// Off by default: every playground path is a 404, whatever it carries, exactly like an unknown route.
    #[tokio::test]
    async fn the_playground_is_off_unless_enabled() {
        let state = index_state("den-atlas-playground-off");
        for path in [
            "/playground",
            "/playground/params.json",
            "/playground/similar/movie/1.json",
            "/playground/similar/movie/1.json?w_maker=2",
            "/playground/judged.json",
            "/playground/rows.json",
        ] {
            assert_eq!(get(&state, path).await.status(), 404, "{path}");
        }
        // Enabled without the index routes it is off too: there is nothing to rank with.
        let bare = Arc::new(AppState { playground: true, ..AppState::for_test(None) });
        assert_eq!(get(&bare, "/playground").await.status(), 404);
    }

    /// The page's title autocomplete: the fuzzy title index over both types in one answer, kept to titles
    /// the store has, with the store's title and year. Without the title index it is a 404, which the page
    /// reads as "search with /index/query.json".
    #[tokio::test]
    async fn the_playground_title_search_uses_the_title_index_when_there_is_one() {
        use den_titlesearch::{MediaType, TitleIndex, TitleRecord};
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let Ok(mut state) = Arc::try_unwrap(index_state("den-atlas-playground-titles")) else {
            panic!("fresh state has one owner")
        };
        state.playground = true;
        let without = Arc::new(state);
        assert_eq!(get(&without, "/playground/titles.json?q=").await.status(), 404);
        let Ok(mut state) = Arc::try_unwrap(without) else { panic!("one owner") };
        let record = |tmdb_id, media_type, title: &str, popularity| TitleRecord {
            tmdb_id,
            media_type,
            title: title.into(),
            popularity,
        };
        let index = TitleIndex::build(vec![
            record(1, MediaType::Movie, "One", 10.0),
            // More popular, but not in the store: it can have no row, so it is not offered.
            record(999, MediaType::Movie, "One Piece", 90.0),
        ]);
        state.titles = Some(Arc::new(crate::titles::TitleSearch::with_index(index)));
        let on = Arc::new(state);
        let probe = get(&on, "/playground/titles.json?q=").await;
        assert_eq!(probe.status(), 200);
        assert_eq!(probe.headers()["cache-control"], "no-store");
        let hits = json(body_of(get(&on, "/playground/titles.json?q=one").await).await);
        let keys: Vec<&str> =
            hits["titles"].as_array().unwrap().iter().map(|t| t["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["movie:1"], "{hits}");
        assert_eq!(hits["titles"][0]["title"], "One");
    }

    /// On, the page and its knobs are served, a tuned row answers `no-store`, and a bad value is a 400
    /// naming the parameter. The production route never reads an override, on or off.
    #[tokio::test]
    async fn the_playground_tunes_only_its_own_route() {
        let off = index_state("den-atlas-playground-a");
        let on = {
            let Ok(mut state) = Arc::try_unwrap(index_state("den-atlas-playground-b")) else {
                unreachable!()
            };
            state.playground = true;
            Arc::new(state)
        };
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();

        let page = get(&on, "/playground").await;
        assert_eq!(page.status(), 200);
        let page = body_of(page).await;
        assert!(page.contains("Tuning playground"));
        assert!(page.contains("Inspect why a title is missing"));
        let knobs = json(body_of(get(&on, "/playground/params.json").await).await);
        let maker = knobs["knobs"].as_array().unwrap().iter().find(|k| k["name"] == "w_maker").unwrap();
        assert_eq!(maker["default"], 1.2, "the form is pre-filled with production's value");

        let tuned = get(&on, "/playground/similar/movie/1.json?limit=200").await;
        assert_eq!(tuned.headers()["cache-control"], "no-store");
        let tuned = json(body_of(tuned).await);
        let production = json(body_of(get(&on, "/index/similar/movie/1.json?limit=200").await).await);
        // The playground ranks the mixed row, as `mixed` serves it.
        let keys: Vec<&serde_json::Value> =
            tuned["titles"].as_array().unwrap().iter().map(|t| &t["key"]).collect();
        let served: Vec<String> = production["mixed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| format!("{}:{}", t["type"].as_str().unwrap(), t["id"]))
            .collect();
        assert_eq!(
            serde_json::json!(keys),
            serde_json::json!(served),
            "default parameters are production's row"
        );
        assert_eq!(tuned["changed"], serde_json::json!([]));
        assert!(tuned["titles"][0]["signals"]["maker"]["points"].is_number(), "{tuned}");

        let short = json(body_of(get(&on, "/playground/similar/movie/1.json?max_row=1").await).await);
        assert_eq!(short["titles"].as_array().unwrap().len(), 1);
        assert_eq!(short["changed"], serde_json::json!(["max_row"]));

        for (query, name) in [("w_maker=11", "w_maker"), ("w_makr=1", "w_makr"), ("pool_k=1.5", "pool_k")] {
            let resp = get(&on, &format!("/playground/similar/movie/1.json?{query}")).await;
            assert_eq!(resp.status(), 400, "{query}");
            assert!(body_of(resp).await.contains(name), "{query}");
        }

        // The judged-set score: every case, split into its halves, production's means beside the tuned ones.
        let judged = get(&on, "/playground/judged.json").await;
        assert_eq!(judged.headers()["cache-control"], "no-store");
        let judged = json(body_of(judged).await);
        let cases = judged["cases"].as_array().unwrap().len();
        assert_eq!(cases, crate::raileval::embedded().len());
        assert_eq!(
            judged["dev"]["n"].as_u64().unwrap() + judged["test"]["n"].as_u64().unwrap(),
            cases as u64
        );
        assert_eq!(judged["dev"]["tuned"], judged["dev"]["production"], "untuned is production");
        let moved = json(body_of(get(&on, "/playground/judged.json?w_maker=0").await).await);
        assert_eq!(moved["changed"], serde_json::json!(["w_maker"]));
        let bad = get(&on, "/playground/judged.json?w_makr=0").await;
        assert_eq!(bad.status(), 400);

        // Several seeds in one request, each row the one `/playground/similar` gives it alone.
        let rows = get(&on, "/playground/rows.json?seeds=movie:1,series:4&w_maker=0&limit=5").await;
        assert_eq!(rows.headers()["cache-control"], "no-store");
        let rows = json(body_of(rows).await);
        assert_eq!(rows["changed"], serde_json::json!(["w_maker"]));
        let keys: Vec<&serde_json::Value> =
            rows["rows"].as_array().unwrap().iter().map(|r| &r["key"]).collect();
        assert_eq!(serde_json::json!(keys), serde_json::json!(["movie:1", "series:4"]));
        let alone = json(body_of(get(&on, "/playground/similar/movie/1.json?w_maker=0&limit=5").await).await);
        assert_eq!(rows["rows"][0]["titles"], alone["titles"]);
        assert!(rows.get("judged").is_none(), "the judged scores only when asked for");
        let with_judged =
            json(body_of(get(&on, "/playground/rows.json?seeds=movie:1&w_maker=0&judged=1").await).await);
        assert_eq!(with_judged["judged"], moved, "the same answer judged.json gives");
        let defaults = json(body_of(get(&on, "/playground/rows.json").await).await);
        assert_eq!(defaults["rows"].as_array().unwrap().len(), crate::playground::DEFAULT_SEEDS.len());
        let inspected = json(
            body_of(get(&on, "/playground/rows.json?seeds=movie:1&inspect=movie:999&limit=5").await).await,
        );
        let why = &inspected["rows"][0]["inspection"];
        assert_eq!(why["key"], "movie:999");
        assert_eq!(why["retrieved"], false);
        let reason_codes: Vec<&str> =
            why["reasons"].as_array().unwrap().iter().filter_map(|r| r["code"].as_str()).collect();
        assert!(reason_codes.contains(&"not_retrieved") && reason_codes.contains(&"missing_labels"), "{why}");
        assert_eq!(get(&on, "/playground/rows.json?seeds=movie:1&limit=50").await.status(), 200);
        let none = json(body_of(get(&on, "/playground/rows.json?seeds=").await).await);
        assert_eq!(none["rows"], serde_json::json!([]));
        let many = (1..=13).map(|id| format!("movie:{id}")).collect::<Vec<_>>().join(",");
        for query in [
            format!("/playground/rows.json?seeds={many}"),
            "/playground/similar/movie/1.json?seeds=movie:1".into(),
            // Per seed, rows.json shows at most 50, though one seed's route shows up to 200.
            "/playground/rows.json?seeds=movie:1&limit=51".into(),
        ] {
            assert_eq!(get(&on, &query).await.status(), 400, "{query}");
        }

        // Filters and watched titles. Movie 2 is `tone=bleak`, movie 3 `tone=comic`.
        let ids = |answer: &serde_json::Value| -> Vec<u64> {
            answer["titles"].as_array().unwrap().iter().map(|t| t["id"].as_u64().unwrap()).collect()
        };
        let plain = json(body_of(get(&on, "/playground/similar/movie/1.json").await).await);
        assert!(ids(&plain).contains(&2) && ids(&plain).contains(&3), "{plain}");
        let bleak = json(body_of(get(&on, "/playground/similar/movie/1.json?filter.tone=bleak").await).await);
        assert_eq!(ids(&bleak), [2], "a filter keeps only what carries it");
        let seen = json(body_of(get(&on, "/playground/similar/movie/1.json?watched=movie:2").await).await);
        assert!(!ids(&seen).contains(&2), "a watched title is dropped");

        // You Might Also Like rides in rows.json: the suggest seeds' pooled rows, minus the seeds.
        let suggested = json(body_of(get(&on, "/playground/rows.json?seeds=&suggest=movie:1").await).await);
        let pooled: Vec<&str> = suggested["suggest"]["titles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap())
            .collect();
        assert!(!pooled.is_empty() && !pooled.contains(&"movie:1"), "{suggested}");
        assert_eq!(suggested["suggest"]["titles"][0]["production"], 1, "untuned, production's pool");

        // Export, then import: the same state, and a snapshot the import ignores.
        let query = "seeds=movie:1&suggest=&inspect=movie:2&w_maker=0.5&watched=movie:3&filter.ending=bittersweet&limit=5";
        let exported =
            json(body_of(get(&on, &format!("/playground/export.json?{query}&judged=1")).await).await);
        assert_eq!(exported["format"], "den-atlas-playground");
        assert_eq!(exported["snapshot"]["changed"], serde_json::json!(["w_maker"]));
        assert_eq!(exported["snapshot"]["rows"][0]["key"], "movie:1");
        assert!(exported["snapshot"]["judged"]["dev"]["n"].is_number(), "asked for, so judged");
        assert!(exported["snapshot"]["at"].as_str().unwrap().ends_with('Z'));
        let imported = post(&on, "/playground/import.json", &exported.to_string()).await;
        assert_eq!(imported.status(), 200);
        let imported = json(body_of(imported).await);
        assert_eq!(imported["state"], exported["state"]);
        assert_eq!(
            crate::playground::State::parse(imported["query"].as_str().unwrap()).unwrap(),
            crate::playground::State::parse(query).unwrap()
        );
        let refused = post(&on, "/playground/import.json", r#"{"format":"x"}"#).await;
        assert_eq!(refused.status(), 400);
        assert_eq!(post(&off, "/playground/import.json", "{}").await.status(), 404, "off is off");

        // An override on the production route is ignored with the playground on or off.
        for state in [&on, &off] {
            let plain = body_of(get(state, "/index/similar/movie/1.json").await).await;
            let asked = body_of(get(state, "/index/similar/movie/1.json?max_row=1&w_maker=0").await).await;
            assert_eq!(asked, plain);
        }
    }

    /// The taxonomy, label rows (paged, per type, an encoded label) and More Like This, from a real fixture
    /// index — and the descriptor says the routes exist.
    #[tokio::test]
    async fn index_queries_answer_from_the_dataset() {
        let state = index_state("den-atlas-index");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let taxonomy = get(&state, "/index/taxonomy.json").await;
        assert_eq!(taxonomy.headers()["cache-control"], DATASET_ANSWER);
        let taxonomy = json(body_of(taxonomy).await);
        assert_eq!(taxonomy["subgenres"], serde_json::json!(["Heist", "Campy/Cult"]));
        assert_eq!(taxonomy["moods"], serde_json::json!(["Tense"]));
        // The labelling pass's version is NOT in the store; both routes that name it read it off the
        // index, which the load stamps from the manifest. Miss that and these answer "".
        assert_eq!(taxonomy["taxonomyVersion"], "t02", "{taxonomy}");
        // A bare name list is not the dataset's description; it points at the route that is.
        let pointer = taxonomy["schema"].as_str().expect("taxonomy names the schema route");
        let schema = get(&state, pointer).await;
        assert_eq!(schema.status(), 200, "{pointer}");
        let schema = json(body_of(schema).await);
        assert_eq!(schema["taxonomyVersion"], "t02", "{schema}");
        // 12 titles, 8 of them unlabelled: `count` and `denominator` must differ, or a client reports a
        // fraction of the corpus as though it were the whole of it.
        assert_eq!(schema["population"]["count"], 12);
        assert_eq!(
            schema["fields"]["tone"]["coverage"],
            serde_json::json!({
                "count": 3, "denominator": 12, "ratio": 0.25
            })
        );
        assert_eq!(schema["fields"]["mood"]["coverage"]["count"], 1);

        for (path, want) in [
            ("/index/rows/movie/subgenre/Heist.json", serde_json::json!([1, 2, 3])),
            ("/index/rows/movie/subgenre/Heist.json?skip=1&limit=1", serde_json::json!([2])),
            ("/index/rows/series/subgenre/Heist.json", serde_json::json!([4])),
            ("/index/rows/movie/subgenre/Campy%2FCult.json", serde_json::json!([3])),
            ("/index/rows/movie/mood/Tense.json", serde_json::json!([1])),
            // The POOLED scorer, which is the only one now: the store is the dataset, so there is no
            // store-less arm left for a fixture to fall into. Movie 2 leads — it is a strong PLOT
            // neighbour (90,10,0 against 100,0,0) and shares movie 1's Drama, where movie 3 is a premise
            // neighbour in another genre. Drawing candidates from both spaces is the whole point of
            // pooling; the pre-pooled scorer drew them from the premise index alone and answered 3, 2.
            ("/index/similar/movie/1.json", serde_json::json!([2, 3])),
            // The rail is scrolled, so it pages. Absent both params it answers the first screenful, which
            // is what every existing caller expects.
            ("/index/similar/movie/1.json?skip=1", serde_json::json!([3])),
            ("/index/similar/movie/1.json?limit=1", serde_json::json!([2])),
            ("/index/similar/movie/1.json?skip=1&limit=1", serde_json::json!([3])),
            ("/index/similar/movie/1.json?skip=99", serde_json::json!([])),
        ] {
            let answer = json(body_of(get(&state, path).await).await);
            assert_eq!(answer["ids"], want, "{path}");
            if path.starts_with("/index/similar/") {
                // `total` is the whole row, not the page, so a client knows whether to keep scrolling.
                assert_eq!(answer["total"], 2, "{path}");
            }
            if path.starts_with("/index/rows/") {
                // Titles of that type in the CORPUS: three movies, nine series. It used to read 1 for
                // series, because the denominator came from `facets.bin` and that blob described four of
                // the twelve titles — so "1 of 1 series is a heist" where the honest answer is 1 of 9.
                let denominator = if path.contains("/series/") { 9 } else { 3 };
                assert_eq!(answer["coverage"]["denominator"], denominator, "{path}");
            }
        }

        // Beside `ids`, the row mixing films and series, typed and paged the same way: series 4 has movie 1's
        // own vectors, and the eight blank series carry no labels to gate them on. Its films keep the order
        // `ids` gives them.
        let typed = |keys: &[(&str, u32)]| -> serde_json::Value {
            keys.iter().map(|&(kind, id)| serde_json::json!({ "type": kind, "id": id })).collect()
        };
        let mixed: Vec<(&str, u32)> = [("series", 4), ("movie", 2), ("movie", 3)]
            .into_iter()
            .chain((101..=108).map(|id| ("series", id)))
            .collect();
        for (path, want) in [
            ("/index/similar/movie/1.json", &mixed[..]),
            ("/index/similar/movie/1.json?skip=1&limit=1", &mixed[1..2]),
            ("/index/similar/movie/1.json?skip=99", &[][..]),
        ] {
            let answer = json(body_of(get(&state, path).await).await);
            assert_eq!(answer["mixed"], typed(want), "{path}");
            assert_eq!(answer["mixedTotal"], mixed.len(), "{path}");
        }
        assert!(body_of(get(&state, "/dataset.json").await).await.contains(r#""queries":true"#));
    }

    /// Off by default, and a malformed question is a 404 that never loads the index.
    #[tokio::test]
    async fn index_queries_are_off_unless_configured_and_refuse_malformed_paths() {
        let off = Arc::new(AppState::for_test(None));
        assert_eq!(get(&off, "/index/taxonomy.json").await.status(), 404);
        let state = index_state("den-atlas-index-bad");
        for path in [
            "/index/rows/movie/genre/Heist.json",
            "/index/rows/anime/subgenre/Heist.json",
            "/index/similar/movie/abc.json",
            "/index/nope.json",
        ] {
            assert_eq!(get(&state, path).await.status(), 404, "{path}");
        }
    }

    /// A stand-in den-embed answering every request with `vector`, and how many texts other than the warm-up
    /// it was asked to embed.
    async fn fake_embed(vector: &'static str) -> (crate::EmbedProxy, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                // Until the JSON body's closing brace: the head and the body can arrive in separate reads.
                let mut seen = Vec::new();
                let mut buf = vec![0u8; 16 * 1024];
                while !seen.contains(&b'}') {
                    match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                if !String::from_utf8_lossy(&seen).contains(r#""text":"warm""#) {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let body = format!(r#"{{"vector":{vector},"dims":3,"model":"m"}}"#);
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let proxy = crate::EmbedProxy {
            transport: crate::EmbedTransport::Remote {
                client: reqwest::Client::new(),
                base: format!("http://{addr}"),
            },
            inflight: Arc::new(tokio::sync::Semaphore::new(4)),
            readiness: Arc::new(std::sync::Mutex::new(crate::EmbedReadiness::Ready)),
        };
        (proxy, asked)
    }

    async fn post(state: &Arc<AppState>, uri: &str, body: &str) -> axum::response::Response {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        let req = HttpRequest::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        handle(State(Arc::clone(state)), req).await
    }

    /// Plain neighbours, semantic search through den-embed, and the facet lane — with and without a theme to
    /// rank the matches by.
    #[tokio::test]
    async fn neighbours_semantic_search_and_the_facet_lane() {
        let dir = std::env::temp_dir().join(format!("den-atlas-search-{}", std::process::id()));
        let ds = crate::queries::write_fixture(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        let state = Arc::new(AppState {
            index: Some(index),
            embed: Some(fake_embed("[0,100,0]").await.0),
            ..AppState::for_test(Some(ds))
        });
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();

        let neighbours = json(body_of(get(&state, "/index/neighbours/movie/1.json").await).await);
        assert_eq!(neighbours["ids"], serde_json::json!([2, 3]));
        // The embedded query sits on movie 3.
        let search = get(&state, "/index/search.json?q=campy+fun").await;
        assert_eq!(
            search.headers()["cache-control"],
            DATASET_ANSWER,
            "an embedded answer changes only with the dataset"
        );
        let search = json(body_of(search).await);
        assert_eq!(
            (&search["titles"][0]["type"], &search["titles"][0]["id"]),
            (&serde_json::json!("movie"), &serde_json::json!(3))
        );
        // Each hit carries its score, and the scan its spread, so a client can floor what barely stands out.
        assert_eq!(search["titles"][0]["score"], 10_000);
        assert!(search["mean"].is_f64() && search["sd"].as_f64().unwrap() > 0.0, "{search}");

        // The facet lane is /index/query.json's answer as ids: one reading and one ranking, not a second copy.
        // `not bleak` drops movies 1 and 2 by a plot facet, which the lane's own reading used to have no table for.
        for q in ["korean%20movies", "korean+heist", "korean+not+bleak"] {
            let lane = json(body_of(get(&state, &format!("/index/facets.json?q={q}")).await).await);
            let query = json(body_of(get(&state, &format!("/index/query.json?q={q}&limit=50")).await).await);
            let ids: Vec<serde_json::Value> = query["hits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| serde_json::json!({"type": h["type"], "id": h["id"]}))
                .collect();
            assert!(!ids.is_empty(), "{q}: {query}");
            assert_eq!(lane["titles"], serde_json::Value::from(ids), "{q}");
            assert_eq!(lane["facet"]["country"], "KR");
            assert_eq!(lane["facet"]["leftover"], query["parse"]["leftover"]);
        }
        let none = json(body_of(get(&state, "/index/facets.json?q=heist").await).await);
        assert_eq!(none["facet"], serde_json::Value::Null);
    }

    /// A text searched again is answered from the memo, not by another den-embed call — on every route that
    /// embeds it.
    #[tokio::test]
    async fn a_repeated_search_embeds_once() {
        let dir = std::env::temp_dir().join(format!("den-atlas-memo-{}", std::process::id()));
        let ds = crate::queries::write_fixture(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        let (proxy, asked) = fake_embed("[0,100,0]").await;
        let state =
            Arc::new(AppState { index: Some(index), embed: Some(proxy), ..AppState::for_test(Some(ds)) });
        let asked = || asked.load(std::sync::atomic::Ordering::SeqCst);
        let first = get(&state, "/index/search.json?q=campy+fun").await;
        assert_eq!(first.status(), 200);
        assert_eq!(asked(), 1);
        let again = body_of(get(&state, "/index/search.json?q=campy+fun").await).await;
        assert_eq!(body_of(first).await, again, "the remembered vector ranked differently");
        assert_eq!(asked(), 1, "the same text was embedded twice");
        get(&state, "/index/search.json?q=something+else").await;
        assert_eq!(asked(), 2, "a new text was answered from the memo");
        assert_eq!(state.embed_memo.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A search den-embed should have ranked but could not is cached briefly, so the ranked answer replaces it
    /// once den-embed is back; one it had nothing to rank is cached like any dataset answer.
    #[tokio::test]
    async fn an_unembedded_search_is_cached_briefly() {
        let dir = std::env::temp_dir().join(format!("den-atlas-unembedded-{}", std::process::id()));
        let ds = crate::queries::write_fixture(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        // Nothing listens on the discard port, so every embed fails at once.
        let down = crate::EmbedProxy {
            transport: crate::EmbedTransport::Remote {
                client: reqwest::Client::new(),
                base: "http://127.0.0.1:9".to_owned(),
            },
            inflight: Arc::new(tokio::sync::Semaphore::new(4)),
            readiness: Arc::new(std::sync::Mutex::new(crate::EmbedReadiness::Ready)),
        };
        let state =
            Arc::new(AppState { index: Some(index), embed: Some(down), ..AppState::for_test(Some(ds)) });
        for path in ["/index/query.json?q=zzzz", "/index/facets.json?q=korean+heist"] {
            let resp = get(&state, path).await;
            assert_eq!(resp.status(), 200, "{path}");
            assert_eq!(resp.headers()["cache-control"], "public, max-age=300", "{path}");
        }
        let unthemed = get(&state, "/index/facets.json?q=korean+movies").await;
        assert_eq!(unthemed.headers()["cache-control"], DATASET_ANSWER);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Search in one request: an exact title returns only scored query matches, a typo still finds its title, a
    /// country filters, a label and a plot facet each propose and lift their titles — and the reading comes back.
    #[tokio::test]
    async fn query_searches_titles_facets_labels_and_plot_facets_in_one_ranking() {
        let state = index_state("den-atlas-query");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let ask = |q: &str| format!("/index/query.json?q={}", q.replace(' ', "+"));
        let keys = |answer: &serde_json::Value| -> Vec<String> {
            answer["hits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| format!("{}:{}", h["type"].as_str().unwrap(), h["id"]))
                .collect()
        };

        // "One" is exact. More Like This for movie 1 is 3 then 2, but neither matched this query and search
        // must not reinsert them with score zero merely to fill the page.
        let one = json(body_of(get(&state, &ask("one")).await).await);
        assert_eq!(keys(&one), ["movie:1"], "{one}");
        assert!(one["hits"].as_array().unwrap().iter().all(|h| h["score"].as_f64().unwrap() > 0.0));
        assert_eq!(one["hits"][0]["title"], "One");
        assert_eq!(one["hits"][0]["posterPath"], "/1.jpg");
        assert_eq!(one["hits"][0]["imdbId"], "tt0000001", "from the facts, so a client needn't ask TMDB");
        assert!(one["hits"][0]["f"]["t"].as_f64().unwrap() >= 0.6);

        let typo = json(body_of(get(&state, &ask("thre")).await).await);
        assert_eq!(keys(&typo)[0], "movie:3", "{typo}");

        // Korean films only, most voted first; the Korean series is another type.
        let korean = json(body_of(get(&state, &ask("korean movies")).await).await);
        assert_eq!(keys(&korean), ["movie:2", "movie:1"], "{korean}");
        assert_eq!(korean["parse"]["country"], "KR");

        // The Heist label proposes all four; the series carries it most confidently.
        let heist = json(body_of(get(&state, &ask("heist")).await).await);
        assert_eq!(keys(&heist)[0], "series:4", "{heist}");
        assert_eq!(heist["parse"]["labels"], serde_json::json!(["Heist"]));

        // Bleak: movie 1 is sure of it, movie 2 only a little; nothing else is proposed.
        let bleak = json(body_of(get(&state, &ask("bleak")).await).await);
        assert_eq!(keys(&bleak), ["movie:1", "movie:2"], "{bleak}");
        assert_eq!(bleak["parse"]["plotFacets"], serde_json::json!(["tone=bleak"]));

        let empty = json(body_of(get(&state, &ask("zzzz")).await).await);
        assert_eq!(empty["hits"], serde_json::json!([]));

        // Someone behind a title: the title, and who they are.
        let director = json(body_of(get(&state, &ask("a director")).await).await);
        assert_eq!(keys(&director)[0], "movie:1", "{director}");
        assert_eq!(director["people"][0]["name"], "A Director");
        assert_eq!(director["people"][0]["id"], 11);
        assert_eq!(director["hits"][0]["f"]["p"], 1.0);

        // A title by another of its names.
        let uno = json(body_of(get(&state, &ask("uno")).await).await);
        assert_eq!(keys(&uno)[0], "movie:1", "{uno}");
        assert_eq!(uno["people"], serde_json::json!([]));
    }

    /// Unified query search scans the optional premise index with the same query vector, admits a title only
    /// that representation found, and remains plot-semantic when a dataset does not ship the optional pair.
    #[tokio::test]
    async fn query_search_uses_premise_semantics_and_preserves_plot_only_fallback() {
        let answer = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let dir = std::env::temp_dir().join(format!("den-atlas-query-premise-{}", std::process::id()));
        let ds = crate::queries::write_fixture(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        let state = Arc::new(AppState {
            index: Some(index),
            embed: Some(fake_embed("[0,100,0]").await.0),
            ..AppState::for_test(Some(ds))
        });
        let with_premise = answer(body_of(get(&state, "/index/query.json?q=zzzz").await).await);
        let first = &with_premise["hits"][0];
        assert_eq!((&first["type"], &first["id"]), (&serde_json::json!("movie"), &serde_json::json!(2)));
        assert_eq!(first["f"]["semPlot"], 0.0, "movie 2 is not a strong plot-vector answer");
        assert!(first["f"]["semPremise"].as_f64().unwrap() > 0.0, "{with_premise}");

        let dir = std::env::temp_dir().join(format!("den-atlas-query-plot-only-{}", std::process::id()));
        // A store with no premise vectors. Dropping the premise BLOBS from the dataset used to do this;
        // the premise index is a section of the store now, so the store is what has to lack it.
        let ds = crate::queries::write_fixture_plot_only(&dir);
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        let state = Arc::new(AppState {
            index: Some(index),
            embed: Some(fake_embed("[0,100,0]").await.0),
            ..AppState::for_test(Some(ds))
        });
        let plot_only = answer(body_of(get(&state, "/index/query.json?q=zzzz").await).await);
        let first = &plot_only["hits"][0];
        assert_eq!((&first["type"], &first["id"]), (&serde_json::json!("movie"), &serde_json::json!(3)));
        assert!(first["f"]["semPlot"].as_f64().unwrap() > 0.0, "{plot_only}");
        assert_eq!(first["f"]["semPremise"], 0.0);
    }

    /// A search's `total` is a retrieval pool, and the answer itself must say so and say how much of the corpus
    /// could answer each constraint: a parameter filters, a word read as a country only discounts, a plot facet
    /// only lifts — each out of the titles of the type asked for, and a series-only fact out of the series.
    #[tokio::test]
    async fn a_search_reports_each_constraint_and_what_its_coverage_is_out_of() {
        let state = index_state("den-atlas-query-coverage");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let answer = json(
            body_of(
                get(
                    &state,
                    "/index/query.json?q=bleak+korean+movies&language=ko&runtime_max=90&broadcaster=Q7",
                )
                .await,
            )
            .await,
        );
        assert_eq!(answer["semantics"]["total"], "retrievedCandidatesNotCorpusCount", "{answer}");
        let coverage = &answer["coverage"];
        assert_eq!(coverage["population"], 12);
        assert_eq!(coverage["mediaType"], "movie");
        assert_eq!(coverage["denominator"], 3, "the fixture's three films");
        let field = |name: &str| &coverage["fields"][name];
        assert_eq!(field("country")["value"], "KR");
        assert_eq!(field("country")["applied"], "discount");
        assert_eq!((&field("country")["count"], &field("country")["denominator"]), (&3.into(), &3.into()));
        assert_eq!(field("language")["applied"], "filter");
        assert_eq!(field("mediaType")["applied"], "filter");
        assert_eq!(field("tone")["value"], serde_json::json!(["bleak"]));
        assert_eq!(field("tone")["applied"], "boost");
        assert_eq!(field("tone")["count"], 3, "every film has a tone on record");
        assert_eq!(field("runtimeMinutes")["appliesTo"], "movie");
        assert_eq!(field("broadcaster")["applied"], "require");
        assert_eq!(field("broadcaster")["denominator"], 9, "out of the series, whatever type was asked for");

        // Nothing named: no constraint, and the whole corpus is the denominator.
        let plain = json(body_of(get(&state, "/index/query.json?q=zzzz").await).await);
        assert_eq!(plain["coverage"]["fields"], serde_json::json!({}));
        assert_eq!(plain["coverage"]["denominator"], 12);
        assert_eq!(plain["coverage"]["mediaType"], serde_json::Value::Null);
        assert_eq!(plain["ignored"], serde_json::json!([]));
        assert!(plain.get("unknownValues").is_none(), "{plain}");
    }

    /// A parameter the route does not read, or one whose value it cannot use, is named rather than dropped in
    /// silence: `country=FI` is not a parameter, and an answer that looked like Finland's would be wrong. A
    /// language no title is in still filters, so it is named too: what is left is the titles with none on record.
    #[tokio::test]
    async fn a_search_names_the_parameters_it_did_not_apply() {
        let state = index_state("den-atlas-query-ignored");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let unread = json(
            body_of(
                get(
                    &state,
                    "/index/query.json?q=zzzz&country=FI&decade=1980&type=film&year_min=soon&language=fin",
                )
                .await,
            )
            .await,
        );
        assert_eq!(
            unread["ignored"],
            serde_json::json!(["country", "decade", "type", "year_min", "language"])
        );
        assert!(unread.get("unknownValues").is_none(), "{unread}");

        let nowhere = json(body_of(get(&state, "/index/query.json?q=zzzz&language=ZZ&limit=5").await).await);
        assert_eq!(nowhere["ignored"], serde_json::json!([]));
        assert_eq!(nowhere["unknownValues"], serde_json::json!(["language:zz"]));
        assert_eq!(
            nowhere["coverage"]["fields"]["language"]["applied"], "filter",
            "still applied, and named"
        );

        // A ruled-out phrase that names nothing atlas holds rules nothing out, and is named the same way.
        let scary = json(body_of(get(&state, "/index/query.json?q=heist+not+too+scary").await).await);
        assert_eq!(scary["unknownValues"], serde_json::json!(["not:too scary"]), "{scary}");
    }

    /// A hit the corpus has no card for is named from TMDB's export, and says so; a carded hit does not.
    #[tokio::test]
    async fn a_search_hit_named_by_tmdb_says_so() {
        use den_titlesearch::{MediaType, TitleIndex, TitleRecord};
        let Ok(mut state) = Arc::try_unwrap(index_state("den-atlas-query-title-from")) else {
            unreachable!()
        };
        let record = |tmdb_id, title: &str| TitleRecord {
            tmdb_id,
            media_type: MediaType::Movie,
            title: title.into(),
            popularity: 50.0,
        };
        let index = TitleIndex::build(vec![record(1, "One"), record(999, "Zanzibar Zephyr")]);
        state.titles = Some(Arc::new(crate::titles::TitleSearch::with_index(index)));
        let state = Arc::new(state);
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let answer = json(body_of(get(&state, "/index/query.json?q=zanzibar+zephyr").await).await);
        let hits = answer["hits"].as_array().unwrap();
        let named = hits.iter().find(|h| h["id"] == 999).unwrap_or_else(|| panic!("{answer}"));
        assert_eq!((&named["title"], &named["titleFrom"]), (&"Zanzibar Zephyr".into(), &"tmdb".into()));
        let carded = json(body_of(get(&state, "/index/query.json?q=one").await).await);
        let one = carded["hits"].as_array().unwrap().iter().find(|h| h["id"] == 1).unwrap();
        assert!(one.get("titleFrom").is_none(), "{one}");
    }

    /// Every route the schema lists with an example resolves, so the document cannot advertise a path the router
    /// does not answer.
    #[tokio::test]
    async fn every_route_the_schema_lists_resolves() {
        let state = index_state("den-atlas-schema-routes");
        let schema: serde_json::Value =
            serde_json::from_str(&body_of(get(&state, "/index/schema.json").await).await).unwrap();
        let examples: Vec<&str> =
            schema["routes"].as_array().unwrap().iter().filter_map(|r| r["example"].as_str()).collect();
        assert!(examples.len() >= 8, "{examples:?}");
        for example in examples {
            let status = get(&state, example).await.status();
            // Semantic search answers 503 without den-embed, which this state has none of: routed, not missing.
            assert!(status == 200 || status == 503, "{example} answered {status}");
        }
    }

    /// A JSON answer is always whole. A slice of one cannot be audited for prose, so a Range is answered with
    /// the full body rather than a 206 the guard would have to refuse.
    #[tokio::test]
    async fn a_range_on_a_json_route_answers_the_whole_body() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        let state = index_state("den-atlas-json-range");
        let req = HttpRequest::builder().uri("/index/schema.json").header("range", "bytes=0-9");
        let resp = handle(State(Arc::clone(&state)), req.body(Body::empty()).unwrap()).await;
        assert_eq!(resp.status(), 200);
        assert!(resp.headers().get("accept-ranges").is_none(), "whole-only JSON advertised byte ranges");
        assert!(serde_json::from_str::<serde_json::Value>(&body_of(resp).await).is_ok());
    }

    /// A word may be both a facet and a title. Reading `brazil` as country BR must not multiply the exact
    /// title's whole score by WRONG_TEXT_FACET merely because Gilliam's film is recorded under other countries.
    #[tokio::test]
    async fn query_search_keeps_the_exact_title_floor_across_an_inferred_facet_collision() {
        let dir = std::env::temp_dir().join(format!("den-atlas-query-brazil-{}", std::process::id()));
        let ds = crate::queries::write_fixture_titled(&dir, "Brazil");
        let index = Arc::new(crate::queries::IndexQueries::new(&ds));
        let state = Arc::new(AppState {
            index: Some(index),
            embed: Some(fake_embed("[0,0,0]").await.0),
            ..AppState::for_test(Some(ds))
        });
        let answer: serde_json::Value =
            serde_json::from_str(&body_of(get(&state, "/index/query.json?q=brazil").await).await).unwrap();
        let first = &answer["hits"][0];
        assert_eq!((&first["type"], &first["id"]), (&serde_json::json!("movie"), &serde_json::json!(1)));
        assert!(first["score"].as_f64().unwrap() >= 1.2, "{answer}");
        assert_eq!(first["f"]["phi"], 1.0, "{answer}");
    }

    /// A plot facet row: the titles carrying every facet named, most confident then most voted, drawn as cards
    /// with what a client's hide rules read, paged — and empty, not an error, for a facet nobody carries.
    #[tokio::test]
    async fn plot_rows_answer_from_the_plot_facets() {
        let state = index_state("den-atlas-plot-rows");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let ids = |answer: &serde_json::Value| -> Vec<u64> {
            answer["titles"].as_array().unwrap().iter().map(|t| t["id"].as_u64().unwrap()).collect()
        };
        // High confidence first (2 and 3), then by votes: 2 has 500, 3 has 50; movie 1 is only medium.
        let bittersweet = json(body_of(get(&state, "/index/plot/movie.json?ending=bittersweet").await).await);
        assert_eq!(ids(&bittersweet), vec![2, 3, 1]);
        assert_eq!(bittersweet["total"], 3);
        assert_eq!(bittersweet["titles"][0]["title"], "Two");
        assert_eq!(bittersweet["titles"][0]["posterPath"], "/2.jpg");
        // Movie 1: primary genre Drama, and crime and drama from its facts.
        assert_eq!(bittersweet["titles"][2]["genreIds"], serde_json::json!([18, 80]));
        // `primaryGenre` is the one name a client DISPLAYS, beside the ids its hide rules filter on. The
        // key is always present, `null` for a title the corpus does not label, so a client can tell "atlas
        // does not know this one" from "this atlas is too old to say".
        assert_eq!(bittersweet["titles"][0]["primaryGenre"], "Drama");
        assert_eq!(bittersweet["titles"][1]["primaryGenre"], "Comedy", "movie 3 is the Comedy one");
        assert!(
            bittersweet["titles"][0].as_object().unwrap().contains_key("primaryGenre"),
            "the key is present even when its value is null"
        );
        let paged = json(
            body_of(get(&state, "/index/plot/movie.json?ending=bittersweet&skip=1&limit=1").await).await,
        );
        assert_eq!(ids(&paged), vec![3]);
        let bleak =
            json(body_of(get(&state, "/index/plot/movie.json?ending=bittersweet&tone=bleak").await).await);
        assert_eq!(ids(&bleak), vec![1, 2], "movie 1 is medium on both; movie 2 is low on tone");
        let series = json(body_of(get(&state, "/index/plot/series.json?ending=bittersweet").await).await);
        assert_eq!(ids(&series), vec![4]);
        for path in ["/index/plot/movie.json?ending=sad", "/index/plot/movie.json"] {
            let resp = get(&state, path).await;
            assert_eq!(resp.status(), 200, "{path}");
            assert_eq!(json(body_of(resp).await)["titles"], serde_json::json!([]), "{path}");
        }
        assert_eq!(get(&state, "/index/plot/anime.json?ending=happy").await.status(), 404);
    }

    /// A merged row answers like any row: the union of its members, in the row order, paged, with the
    /// axis's coverage. Every drawable fixture title ends bittersweet, so `unhappy` is that row exactly.
    #[tokio::test]
    async fn a_merged_row_answers_and_pages_like_any_row() {
        let state = index_state("den-atlas-merged-rows");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let ids = |answer: &serde_json::Value| -> Vec<u64> {
            answer["titles"].as_array().unwrap().iter().map(|t| t["id"].as_u64().unwrap()).collect()
        };
        let member = json(body_of(get(&state, "/index/row/movie.json?ending=bittersweet").await).await);
        let merged = json(body_of(get(&state, "/index/row/movie.json?ending=unhappy").await).await);
        assert_eq!(ids(&merged), vec![2, 3, 1]);
        assert_eq!(merged["titles"], member["titles"]);
        assert_eq!(merged["total"], 3);
        assert_eq!(merged["coverage"]["fields"]["ending"], member["coverage"]["fields"]["ending"]);
        let mut paged = Vec::new();
        for skip in 0..4 {
            let page = json(
                body_of(
                    get(&state, &format!("/index/row/movie.json?ending=unhappy&skip={skip}&limit=1")).await,
                )
                .await,
            );
            assert_eq!(page["total"], 3, "every page names the whole row's total");
            paged.extend(ids(&page));
        }
        assert_eq!(paged, vec![2, 3, 1], "the pages tile the row");
        let series = json(body_of(get(&state, "/index/row/series.json?ending=unhappy").await).await);
        assert_eq!(ids(&series), vec![4]);
        let bleak = json(body_of(get(&state, "/index/row/movie.json?ending=unhappy&tone=bleak").await).await);
        assert_eq!(ids(&bleak), vec![1, 2]);
        let none = json(body_of(get(&state, "/index/row/movie.json?ending=unresolved").await).await);
        assert_eq!(
            (none["titles"].clone(), none["total"].clone()),
            (serde_json::json!([]), serde_json::json!(0))
        );
    }

    /// A row may name a mood or subgenre, alone or with the plot facets: the surest first, then the most voted.
    #[tokio::test]
    async fn rows_name_labels_alone_or_with_plot_facets() {
        let state = index_state("den-atlas-label-rows");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let ids = |answer: &serde_json::Value| -> Vec<u64> {
            answer["titles"].as_array().unwrap().iter().map(|t| t["id"].as_u64().unwrap()).collect()
        };
        // Heist: movies 1 (0.9) and 2 (0.8) are sure of it, 2 has more votes; movie 3 only just (0.6).
        let heist = json(body_of(get(&state, "/index/row/movie.json?subgenre=Heist").await).await);
        assert_eq!(ids(&heist), vec![2, 1, 3], "{heist}");
        assert_eq!(heist["total"], 3);
        assert_eq!(heist["titles"][0]["title"], "Two");
        assert_eq!(heist["titles"][1]["imdbId"], "tt0000001");
        assert!(heist["titles"][0].get("imdbId").is_none(), "a title the facts give no IMDb id carries none");
        // With bleak: movie 1 is sure of both, movie 2 low on tone; movie 3 isn't bleak.
        let bleak = json(body_of(get(&state, "/index/row/movie.json?subgenre=Heist&tone=bleak").await).await);
        assert_eq!(ids(&bleak), vec![1, 2], "{bleak}");
        let tense = json(body_of(get(&state, "/index/row/movie.json?mood=Tense").await).await);
        assert_eq!(ids(&tense), vec![1]);
        let cult = json(body_of(get(&state, "/index/row/movie.json?subgenre=Campy%2FCult").await).await);
        assert_eq!(ids(&cult), vec![3], "a label with a slash, percent-encoded");
        let series = json(body_of(get(&state, "/index/row/series.json?subgenre=Heist").await).await);
        assert_eq!(ids(&series), vec![4]);
        for path in ["/index/row/series.json?mood=Tense", "/index/row/movie.json?mood=Nope"] {
            assert_eq!(
                json(body_of(get(&state, path).await).await)["titles"],
                serde_json::json!([]),
                "{path}"
            );
        }
    }

    /// A row on a fact the schema lists, `country=KR`, used to answer an empty 200 whose coverage said no film
    /// had a country. It is refused, naming the filter, which is the route that serves facts; alongside a
    /// served axis it is refused too, since the row would otherwise ignore it or answer empty.
    #[tokio::test]
    async fn a_row_on_a_field_it_cannot_serve_names_the_filter_instead() {
        let state = index_state("den-atlas-row-unserved");
        for (path, field, filter) in [
            ("/index/row/movie.json?country=KR", "country", "/index/filter/movie/titles.json"),
            ("/index/row/series.json?tone=bleak&decade=1990", "decade", "/index/filter/series/titles.json"),
        ] {
            let resp = get(&state, path).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
            let body: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
            assert_eq!(
                (body["error"].as_str(), body["field"].as_str()),
                (Some("unknown_field"), Some(field))
            );
            assert_eq!(body["filter"], filter);
        }
        let paged = get(&state, "/index/row/movie.json?tone=bleak&skip=0&limit=1").await;
        assert_eq!(paged.status(), StatusCode::OK, "paging is not a field");
    }

    /// Filter counts at the URLs Den Web builds: a canonical one is public, carries an ETag and revalidates to
    /// a 304; any other spelling of the same question is answered — never redirected, since den-edge's relay
    /// drops `Location` — with the same body, privately and briefly, naming the canonical URL in
    /// `Content-Location`; a malformed one is a 400 before anything loads.
    #[tokio::test]
    async fn filter_counts_answer_every_spelling_and_name_the_canonical_one() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        let state = index_state("den-atlas-filter-counts");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();

        let all = get(&state, "/index/filter/movie/counts.json").await;
        assert_eq!(all.status(), 200);
        assert_eq!(all.headers()[header::CACHE_CONTROL], DATASET_ANSWER);
        assert!(all.headers().get(DEGRADED).is_none(), "every kind this state offers answers");
        let all = json(body_of(all).await);
        assert_eq!(all["total"], 3);
        assert_eq!(all["kinds"]["country"]["values"], serde_json::json!({ "DK": 1, "ES": 1, "KR": 2 }));
        assert_eq!(all["kinds"]["country"]["mode"], "and");
        assert_eq!(all["kinds"]["decade"]["mode"], "single");
        assert_eq!(all["ignored"], serde_json::json!([]));
        // Regions: the union of their countries (movie 1 is Korean and Danish), one pick at a time.
        let regions = serde_json::json!({ "east-asian": 2, "nordic": 1, "scandinavian": 1 });
        assert_eq!(all["kinds"]["region"]["values"], regions);
        assert_eq!(all["kinds"]["region"]["labels"]["east-asian"], "East Asian");
        let nordic =
            json(body_of(get(&state, "/index/filter/movie/counts.json?sel=region:nordic").await).await);
        assert_eq!(nordic["total"], 1);
        assert_eq!(nordic["kinds"]["region"]["values"], regions, "counted as the alternative pick");
        assert_eq!(nordic["kinds"]["country"]["values"], serde_json::json!({ "DK": 1, "KR": 1 }));
        let narrowed = get(&state, "/index/filter/movie/titles.json?sel=country:KR,region:east-asian").await;
        let narrowed = json(body_of(narrowed).await);
        assert_eq!(narrowed["total"], 2);
        let schema = json(body_of(get(&state, "/index/schema.json").await).await);
        let listed = schema["filter"]["regions"].as_array().map_or(0, Vec::len);
        assert_eq!(listed, den_index::REGIONS.len(), "{}", schema["filter"]);

        // The web's own URL for Korea and Heist, as `facetCountsUrl` writes it.
        let canonical = "/index/filter/movie/counts.json?sel=country:KR,subgenre:Heist";
        let korean = get(&state, canonical).await;
        let etag = korean.headers()[header::ETAG].clone();
        assert!(korean.headers().get(header::CONTENT_LOCATION).is_none());
        let korean_body = body_of(korean).await;
        let korean = json(korean_body.clone());
        assert_eq!(korean["total"], 2);
        assert_eq!(korean["kinds"]["country"]["values"], serde_json::json!({ "DK": 1, "KR": 2 }));
        assert_eq!(korean["kinds"]["country"]["selected"], serde_json::json!(["KR"]));
        assert_eq!(korean["kinds"]["mood"]["values"], serde_json::json!({ "Tense": 1 }));
        let req = HttpRequest::builder().uri(canonical).header("if-none-match", etag);
        assert_eq!(handle(State(Arc::clone(&state)), req.body(Body::empty()).unwrap()).await.status(), 304);

        // URLSearchParams' spelling, and an unsorted, lowercased one: the same body, named canonically.
        for other in [
            "/index/filter/movie/counts.json?sel=country%3AKR%2Csubgenre%3AHeist",
            "/index/filter/movie/counts.json?sel=subgenre:Heist,country:kr",
            "/index/filter/movie/counts?sel=country:KR,subgenre:Heist,country:KR",
        ] {
            let resp = get(&state, other).await;
            assert_eq!(resp.status(), 200, "{other}");
            assert_eq!(resp.headers()[header::CACHE_CONTROL], "private, max-age=60", "{other}");
            let location = resp.headers()[header::CONTENT_LOCATION].to_str().unwrap().to_owned();
            assert_eq!(location, "counts.json?sel=country:KR,subgenre:Heist", "{other}");
            assert_eq!(body_of(resp).await, korean_body, "{other}");
        }
        let emptied = get(&state, "/index/filter/movie/counts.json?sel=").await;
        assert_eq!(emptied.headers()[header::CONTENT_LOCATION], "counts.json");
        // The path is part of the key: without `.json` even a canonical query is a second spelling.
        let bare = get(&state, "/index/filter/movie/counts?sel=country:KR,subgenre:Heist").await;
        assert_eq!(bare.headers()[header::CACHE_CONTROL], "private, max-age=60");
        assert_eq!(bare.headers()[header::CONTENT_LOCATION], "counts.json?sel=country:KR,subgenre:Heist");

        // A kind this atlas does not know is answered around, and said so; so is a value its kind lacks.
        let unknown = json(body_of(get(&state, "/index/filter/movie/counts.json?sel=nope:1").await).await);
        assert_eq!((&unknown["total"], &unknown["ignored"]), (&3.into(), &serde_json::json!(["nope"])));
        let typo = json(
            body_of(get(&state, "/index/filter/movie/counts.json?sel=mood:tense,tone:blaek").await).await,
        );
        assert_eq!(typo["total"], 0);
        assert_eq!(typo["unknownValues"], serde_json::json!(["mood:tense", "tone:blaek"]));

        // An OR group's `|` is literal in the canonical URL, and `%7C` is a second spelling of it.
        let either = get(&state, "/index/filter/movie/counts.json?sel=country:ES|KR").await;
        assert!(either.headers().get(header::CONTENT_LOCATION).is_none());
        assert_eq!(json(body_of(either).await)["total"], 3, "Spanish or Korean: all three films");
        let encoded = get(&state, "/index/filter/movie/counts.json?sel=country:KR%7CES").await;
        assert_eq!(encoded.headers()[header::CONTENT_LOCATION], "counts.json?sel=country:ES|KR");

        for path in [
            "/index/filter/movie/counts.json?sel=genre:action",
            "/index/filter/movie/counts.json?sel=person:bob",
            "/index/filter/movie/counts.json?sel=genre",
            "/index/filter/movie/counts.json?sel=:1",
            "/index/filter/movie/counts.json?sel=-:x",
        ] {
            let resp = get(&state, path).await;
            assert_eq!(resp.status(), 400, "{path}");
            assert_eq!(json(body_of(resp).await)["error"], "bad_request", "{path}");
        }
        for path in [
            "/index/filter/anime/counts.json",
            "/index/filter/movie/nope.json",
            "/index/filter/movie/values/like.json",
            "/index/facets/movie.json",
            "/index/browse/movie.json",
        ] {
            assert_eq!(get(&state, path).await.status(), 404, "{path}");
        }
    }

    /// One title: the card a row draws, with its labels, plot facets and credited people beside it. A title with
    /// no card is `indexed: false`, never a 404 a client could read as "no such title".
    #[tokio::test]
    async fn a_title_is_its_card_labels_facets_and_people() {
        let state = index_state("den-atlas-title");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let resp = get(&state, "/index/title/movie/1.json").await;
        assert_eq!(resp.status(), 200);
        let title = json(body_of(resp).await);
        let row = json(body_of(get(&state, "/index/row/movie.json?subgenre=Heist").await).await);
        let card = row["titles"].as_array().unwrap().iter().find(|t| t["id"] == 1).cloned().unwrap();
        for (field, value) in card.as_object().unwrap() {
            assert_eq!(&title[field], value, "{field}: the row's card, field for field");
        }
        assert_eq!(title["indexed"], true);
        assert!(title["labels"]["subgenres"].as_array().unwrap().iter().any(|s| s == "Heist"), "{title}");
        assert!(title["plotFacets"].is_object(), "{title}");
        assert!(title["makers"].is_array() && title["cast"].is_array(), "{title}");
        assert!(title.get("franchise").is_none(), "an old store invents no curated franchise");
        assert!(title.get("premiseTags").is_none(), "a store without premise tags names none");
        // What it can be browsed by, each as the filter id it is selected with, named, with its title count.
        for (field, kind, qid) in
            [("companies", "company", "Q60"), ("subjects", "subject", "Q70"), ("places", "place", "Q80")]
        {
            let value = &title[field][0];
            assert_eq!(value["id"], qid, "{field}: {title}");
            assert!(value["name"].is_string() && value["titles"].as_u64() >= Some(1), "{field}: {value}");
            let path = format!("/index/filter/movie/titles.json?sel={kind}:{qid}");
            let selected = json(body_of(get(&state, &path).await).await);
            assert!(
                selected["titles"].as_array().unwrap().iter().any(|t| t["id"] == 1),
                "{path}: {selected}"
            );
        }
        assert!(title.get("networks").is_none(), "a film has no network: {title}");
        let two = json(body_of(get(&state, "/index/title/movie/2.json").await).await);
        assert!(two.get("companies").is_none(), "a title with none names none: {two}");
        assert!(title.get("otherVersions").is_none(), "a store without versions names none");
        let no_versions = json(body_of(get(&state, "/index/versions/movie/1.json").await).await);
        assert_eq!(
            no_versions,
            serde_json::json!({ "seed": { "type": "movie", "id": 1 }, "total": 0, "versions": [] })
        );

        let no_franchise = json(body_of(get(&state, "/index/franchise/movie/1.json").await).await);
        assert!(no_franchise["franchise"].is_null());
        assert_eq!(no_franchise["members"], serde_json::json!([]));
        assert_eq!(no_franchise["total"], 0);

        let unknown = json(body_of(get(&state, "/index/title/movie/999999.json").await).await);
        assert_eq!(
            unknown,
            serde_json::json!({ "type": "movie", "id": 999999, "indexed": false, "minimumAge": null,
                                "maturityRatings": [], "eligible": true })
        );
        assert_eq!(get(&state, "/index/title/anime/1.json").await.status(), 404);
        assert_eq!(get(&state, "/index/title/movie/x.json").await.status(), 404);
    }

    #[tokio::test]
    async fn curated_franchise_metadata_members_and_exclusion_share_one_contract() {
        let Some(state) = franchise_state("den-atlas-curated-franchise", true) else { return };
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let movie = json(body_of(get(&state, "/index/title/movie/1.json").await).await);
        assert_eq!(movie["franchise"]["id"], "fixture:alpha");
        assert_eq!(movie["franchise"]["confidence"], 0.85);
        assert!(movie["franchise"].get("umbrella").is_none());
        let series = json(body_of(get(&state, "/index/title/series/10.json").await).await);
        assert_eq!(series["franchise"]["umbrella"]["id"], "fixture:world");
        assert_eq!(
            movie["premiseTags"],
            serde_json::json!(["wrongly-convicted-banker", "prison-friendship", "found-family"])
        );
        assert_eq!(
            series["premiseTags"],
            serde_json::json!(["found-family", "rise-and-fall-of-a-crime-boss"])
        );
        let facts_only = json(body_of(get(&state, "/index/title/movie/2.json").await).await);
        assert!(facts_only.get("premiseTags").is_none(), "a title with no tags names none: {facts_only}");

        // Other versions: movie:1 and movie:2 adapt one source, movie:2 and series:10 are remakes. movie:1 and
        // series:10 share the curated franchise, so neither is the other's version.
        assert_eq!(
            movie["otherVersions"],
            serde_json::json!([{ "type": "movie", "id": 2, "kind": "source" }])
        );
        assert_eq!(
            facts_only["otherVersions"],
            serde_json::json!([
                { "type": "movie", "id": 1, "kind": "source" },
                { "type": "series", "id": 10, "kind": "remake" },
            ]),
            "release order: 1999 before 2010"
        );
        let versions = json(body_of(get(&state, "/index/versions/series/10.json").await).await);
        assert_eq!(versions["seed"], serde_json::json!({ "type": "series", "id": 10 }));
        assert_eq!(versions["total"], 1);
        assert_eq!(versions["versions"][0]["id"], 2);
        assert_eq!(versions["versions"][0]["kind"], "remake");
        assert_eq!(versions["versions"][0]["title"], "Beta", "a version is a card: {versions}");
        assert!(versions["versions"][0].get("group").is_none(), "movie:2 is in no franchise: {versions}");
        assert_eq!(get(&state, "/index/versions/anime/1.json").await.status(), 404);
        // movie:2's versions are both members of one franchise: shown as that group, each keeping its own kind.
        let grouped = json(body_of(get(&state, "/index/versions/movie/2.json").await).await);
        let groups: Vec<_> =
            grouped["versions"].as_array().unwrap().iter().map(|v| (&v["group"]["id"], &v["kind"])).collect();
        assert_eq!(
            groups,
            [
                (&serde_json::json!("fixture:alpha"), &serde_json::json!("source")),
                (&serde_json::json!("fixture:alpha"), &serde_json::json!("remake"))
            ],
            "{grouped}"
        );
        assert_eq!(grouped["versions"][1]["group"]["era"]["id"], "fixture:alpha:era:tv");

        let movie_row = json(body_of(get(&state, "/index/franchise/movie/1.json").await).await);
        let series_row = json(body_of(get(&state, "/index/franchise/series/10.json").await).await);
        let keys = |row: &serde_json::Value| {
            row["members"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| (m["type"].as_str().unwrap().to_owned(), m["id"].as_u64().unwrap()))
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&movie_row), [("movie".into(), 1), ("series".into(), 10)]);
        assert_eq!(keys(&series_row), [("series".into(), 10), ("movie".into(), 1)]);
        assert_eq!(movie_row["seed"]["era"]["id"], "fixture:alpha:era:film");
        assert_eq!(series_row["seed"]["era"]["id"], "fixture:alpha:era:tv");

        let similar = json(body_of(get(&state, "/index/similar/movie/1.json?limit=200").await).await);
        assert!(
            !similar["mixed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|member| member["type"] == "series" && member["id"] == 10),
            "the dedicated franchise row, not More Like This, owns the other primary member: {similar}"
        );
        // Other versions own theirs too: movie:2 is movie:1's version, and movie:2 reaches the whole franchise.
        let mixed = |row: &serde_json::Value| {
            row["mixed"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| (m["type"].as_str().unwrap().to_owned(), m["id"].as_u64().unwrap()))
                .collect::<Vec<_>>()
        };
        assert!(!mixed(&similar).contains(&("movie".into(), 2)), "{similar}");
        let from_version = json(body_of(get(&state, "/index/similar/movie/2.json?limit=200").await).await);
        assert!(
            !mixed(&from_version).iter().any(|k| *k == ("movie".into(), 1) || *k == ("series".into(), 10)),
            "{from_version}"
        );

        let inspected = json(
            body_of(get(&state, "/playground/rows.json?seeds=movie:1&inspect=series:10&limit=5").await).await,
        );
        let reasons = inspected["rows"][0]["inspection"]["reasons"].as_array().unwrap();
        assert!(reasons.iter().any(|reason| reason["code"] == "primary_franchise"), "{inspected}");
    }

    /// The titles carrying a selection: the very cards `/index/row` draws, paged, with the page in the
    /// canonical URL — which is the cache key, so it carries an ETag and revalidates.
    #[tokio::test]
    async fn filter_titles_page_a_selection_by_canonical_url() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        let state = index_state("den-atlas-filter-titles");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let ids = |answer: &serde_json::Value| -> Vec<u64> {
            answer["titles"].as_array().unwrap().iter().map(|t| t["id"].as_u64().unwrap()).collect()
        };

        let korean = get(&state, "/index/filter/movie/titles.json?sel=country:KR,subgenre:Heist").await;
        assert_eq!(korean.status(), 200);
        assert_eq!(korean.headers()[header::CACHE_CONTROL], DATASET_ANSWER);
        let etag = korean.headers()[header::ETAG].clone();
        let korean = json(body_of(korean).await);
        assert_eq!((ids(&korean), &korean["total"]), (vec![2, 1], &serde_json::json!(2)));
        assert!(korean["order"].as_str().is_some_and(|o| o.len() == 16), "{korean}");
        assert_eq!(korean["coverage"]["country"], serde_json::json!({ "count": 3, "denominator": 3 }));

        // The same card, field for field, that a browse row draws for the same title.
        let row = json(body_of(get(&state, "/index/row/movie.json?subgenre=Heist").await).await);
        let card = |answer: &serde_json::Value, id: u64| {
            answer["titles"].as_array().unwrap().iter().find(|t| t["id"] == id).cloned().unwrap()
        };
        assert_eq!(card(&korean, 1), card(&row, 1));
        assert_eq!(card(&korean, 2), card(&row, 2));

        let page = json(
            body_of(get(&state, "/index/filter/movie/titles.json?sel=subgenre:Heist&skip=1&limit=1").await)
                .await,
        );
        assert_eq!((ids(&page), &page["total"]), (vec![1], &serde_json::json!(3)));
        let top = json(body_of(get(&state, "/index/filter/movie/titles.json").await).await);
        assert_eq!(ids(&top), vec![2, 1, 3], "no selection: most voted first");

        // More like movie 1, in its own order, and within it only the comedy.
        let like = json(body_of(get(&state, "/index/filter/movie/titles.json?sel=like:1").await).await);
        let similar = json(body_of(get(&state, "/index/similar/movie/1.json?limit=200").await).await);
        assert_eq!(serde_json::json!(ids(&like)), similar["ids"], "the similar set, in similarity order");
        assert_eq!(like["order"], "like:1");
        let comedy =
            json(body_of(get(&state, "/index/filter/movie/titles.json?sel=genre:35,like:1").await).await);
        assert_eq!(ids(&comedy), vec![3]);

        // Fans of movie 1: its You Might Also Like, ordered as that row.
        let fans = get(&state, "/index/filter/movie/titles.json?sel=fans:1").await;
        assert_eq!(fans.status(), 200);
        assert_eq!(json(body_of(fans).await)["order"], "fans:1");
        assert_eq!(get(&state, "/index/filter/movie/titles.json?sel=fans:1|2").await.status(), 400);

        // Excluded violence: movie 1 depicts it, movie 2 is on record as not, movie 3 was described and
        // scores nothing — known clean.
        let calm =
            json(body_of(get(&state, "/index/filter/movie/titles.json?sel=-warning:violence").await).await);
        assert_eq!(ids(&calm), vec![2, 3]);

        let req = HttpRequest::builder()
            .uri("/index/filter/movie/titles.json?sel=country:KR,subgenre:Heist")
            .header("if-none-match", etag);
        let revalidated = handle(State(Arc::clone(&state)), req.body(Body::empty()).unwrap()).await;
        assert_eq!(revalidated.status(), 304);

        let other =
            get(&state, "/index/filter/movie/titles.json?limit=500&skip=0&sel=subgenre:Heist,country:kr")
                .await;
        assert_eq!(other.status(), 200);
        assert_eq!(other.headers()[header::CACHE_CONTROL], "private, max-age=60");
        assert_eq!(
            other.headers()[header::CONTENT_LOCATION],
            "titles.json?sel=country:KR,subgenre:Heist&limit=100"
        );
        for path in [
            "/index/filter/movie/titles.json?skip=x",
            "/index/filter/movie/titles.json?skip=1&limit=2",
            "/index/filter/movie/titles.json?sel=genre",
        ] {
            assert_eq!(get(&state, path).await.status(), 400, "{path}");
        }
    }

    /// people.json's `order`: a known one answers and names itself, and anything else is a 400 like any other
    /// parameter the route cannot read.
    #[tokio::test]
    async fn filter_people_order_is_checked() {
        let state = index_state("den-atlas-filter-people-order");
        let credits = get(&state, "/index/filter/movie/people.json?order=credits").await;
        assert_eq!(credits.status(), 200);
        let credits = serde_json::from_str::<serde_json::Value>(&body_of(credits).await).unwrap();
        assert_eq!(credits["order"], "credits");
        for path in [
            "/index/filter/movie/people.json?order=nope",
            "/index/filter/all/people.json?order=credits,name",
            "/index/filter/movie/people.json?order=score",
        ] {
            assert_eq!(get(&state, path).await.status(), 400, "{path}");
        }
    }

    /// people/values/<trait>.json answers for the traits whose values are items; a decade or a role is listed
    /// whole by people/counts.json, and has no route here.
    #[tokio::test]
    async fn filter_people_values_route() {
        let state = index_state("den-atlas-filter-people-values");
        let found = get(&state, "/index/filter/movie/people/values/citizenship.json?q=swe").await;
        assert_eq!(found.status(), 200);
        let found = serde_json::from_str::<serde_json::Value>(&body_of(found).await).unwrap();
        assert_eq!((&found["kind"], &found["mode"]), (&"citizenship".into(), &"and".into()));
        assert_eq!(get(&state, "/index/filter/movie/people/values/citizenship.json?q=s").await.status(), 400);
        for path in [
            "/index/filter/movie/people/values/born.json",
            "/index/filter/movie/people/values/role.json",
            "/index/filter/movie/people/values/nope.json",
        ] {
            assert_eq!(get(&state, path).await.status(), 404, "{path}");
        }
    }

    /// One kind's values under a selection: a prefix search over names and aliases for people, over label
    /// words for the rest — most titles first, labelled.
    #[tokio::test]
    async fn filter_values_search_a_kind_by_prefix() {
        let state = index_state("den-atlas-filter-values");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let bong = json(body_of(get(&state, "/index/filter/movie/values/person.json?q=Bong").await).await);
        assert_eq!(bong["kind"], "person");
        assert_eq!(bong["values"], serde_json::json!([{ "id": "Q2", "name": "Lead Actor", "count": 1 }]));
        let director = json(body_of(get(&state, "/index/filter/movie/values/made.json?q=dir").await).await);
        assert_eq!(director["values"][0]["tmdbId"], 11, "a person's TMDB id, where Wikidata has it");
        let cult = json(body_of(get(&state, "/index/filter/movie/values/subgenre.json?q=cult").await).await);
        assert_eq!(
            cult["values"],
            serde_json::json!([{ "id": "Campy/Cult", "name": "Campy/Cult", "count": 1 }])
        );
        let korean =
            json(body_of(get(&state, "/index/filter/movie/values/decade.json?sel=country:KR").await).await);
        assert_eq!(korean["values"].as_array().unwrap().len(), 2, "{korean}");
        assert_eq!(get(&state, "/index/filter/movie/values/person.json?q=b").await.status(), 400);
        // A page of people without a prefix: the top of the counts, the rest counted but not named.
        let two = json(body_of(get(&state, "/index/filter/movie/values/person.json?limit=2").await).await);
        assert_eq!((two["values"].as_array().unwrap().len(), &two["complete"]), (2, &false.into()));
        let all = json(body_of(get(&state, "/index/filter/movie/values/person.json").await).await);
        assert_eq!(all["values"].as_array().unwrap()[..2], two["values"].as_array().unwrap()[..], "a prefix");
    }

    /// `all` at every filter route: films and series counted together, the types merged by rank within type
    /// and paged like a type's, values over both, and a `like` that names its title's type — the mixed row
    /// `/index/similar` serves. A bare `like` id there is a 400; a typed one spelled otherwise is answered and
    /// named canonically.
    #[tokio::test]
    async fn filter_routes_answer_for_films_and_series_together() {
        let state = index_state("den-atlas-filter-all");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();
        let typed = |answer: &serde_json::Value| -> Vec<(String, u64)> {
            let titles = answer["titles"].as_array().unwrap();
            titles
                .iter()
                .map(|t| (t["type"].as_str().unwrap().to_owned(), t["id"].as_u64().unwrap()))
                .collect()
        };
        let pair = |media: &str, id: u64| (media.to_owned(), id);

        let korean = get(&state, "/index/filter/all/counts.json?sel=country:KR").await;
        assert_eq!(korean.status(), 200);
        assert_eq!(korean.headers()[header::CACHE_CONTROL], DATASET_ANSWER);
        let korean = json(body_of(korean).await);
        assert_eq!(korean["total"], 3, "movies 1 and 2 and series 4");
        assert_eq!(korean["kinds"]["subgenre"]["values"], serde_json::json!({ "Heist": 3 }));

        let top = json(body_of(get(&state, "/index/filter/all/titles.json").await).await);
        let order = vec![pair("movie", 2), pair("series", 4), pair("movie", 1), pair("movie", 3)];
        assert_eq!(typed(&top), order, "most voted first, over both types");
        let page = json(body_of(get(&state, "/index/filter/all/titles.json?skip=1&limit=1").await).await);
        assert_eq!((typed(&page), &page["order"]), (order[1..2].to_vec(), &top["order"]));

        let decades =
            json(body_of(get(&state, "/index/filter/all/values/decade.json?sel=country:KR").await).await);
        assert_eq!(decades["values"].as_array().unwrap().len(), 3, "{decades}");

        let like = json(body_of(get(&state, "/index/filter/all/titles.json?sel=like:movie-1").await).await);
        let similar = json(body_of(get(&state, "/index/similar/movie/1.json?limit=200").await).await);
        let mixed: Vec<(String, u64)> = similar["mixed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["type"].as_str().unwrap().to_owned(), t["id"].as_u64().unwrap()))
            .filter(|&(_, id)| id <= 4)
            .collect();
        assert_eq!(typed(&like), mixed, "the mixed row, in its order, the titles with a card");
        assert_eq!(like["order"], "like:movie-1");

        let fans = json(body_of(get(&state, "/index/filter/all/titles.json?sel=fans:movie-1").await).await);
        let suggest = json(body_of(get(&state, "/index/suggest/movie/1.json?limit=200").await).await);
        assert!(!typed(&suggest).is_empty(), "{suggest}");
        assert_eq!(typed(&fans), typed(&suggest), "the row a title page shows, in its order");
        assert_eq!(fans["order"], "fans:movie-1");

        let spelled = get(&state, "/index/filter/all/counts.json?sel=like:Movie-01").await;
        assert_eq!(spelled.status(), 200);
        assert_eq!(spelled.headers()[header::CONTENT_LOCATION], "counts.json?sel=like:movie-1");
        for path in [
            "/index/filter/all/titles.json?sel=like:1",
            "/index/filter/all/counts.json?sel=like:tv-1",
            "/index/filter/all/titles.json?sel=fans:1",
        ] {
            assert_eq!(get(&state, path).await.status(), 400, "{path}");
        }
        assert_eq!(get(&state, "/index/filter/both/counts.json").await.status(), 404);
    }

    /// A ranked answer from a real fixture index and facts: never what the library owns, another type, or a
    /// hidden title, and never cached.
    #[tokio::test]
    async fn recommend_ranks_what_the_library_does_not_hold() {
        let state = index_state("den-atlas-recommend");
        let body = r#"{"surface":"movies","now":"2026-09-12T00:00:00Z",
            "library":[{"type":"movie","id":1,"weight":1}],
            "owned":[{"type":"movie","id":1}],
            "hide":{"languages":["es"]},
            "candidates":[
              {"type":"movie","id":2,"hint":{"releaseDate":"2026-09-01","popularity":40,"genreIds":[18]}},
              {"type":"movie","id":1,"rank":0,"of":10},
              {"type":"series","id":4,"rank":1,"of":10},
              {"type":"movie","id":99,"hint":{"releaseDate":"2026-09-10","originalLanguage":"es"}}
            ]}"#;
        let resp = post(&state, "/recommend", body).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["cache-control"], "no-store");
        let answer: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        let slides: Vec<(String, u64)> = answer["slides"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["type"].as_str().unwrap().to_owned(), s["id"].as_u64().unwrap()))
            .collect();
        assert_eq!(slides, vec![("movie".to_owned(), 2)], "{answer}");
        let why = &answer["slides"][0]["why"];
        assert!(why["reason"].is_string(), "{answer}");
        for term in ["score", "fit", "profile", "people", "confidence", "fresh", "arrived", "quality", "buzz"]
        {
            assert!(why[term].is_number(), "why.{term} is retained: {answer}");
        }
        assert!(why.get("similar").is_some(), "nullable why.similar is retained: {answer}");
        assert_eq!(answer["facts"], true);
        assert_eq!(answer["datasetVersion"], "v1");
        assert_eq!(answer["libraryUnjudged"], 0);
        assert_eq!(answer["pool"]["libraryIndexed"], 1);
        assert_eq!(answer["pool"]["libraryUnindexed"], 0);
        assert_eq!(answer["pool"]["libraryEmbedded"], 0);
        // Movie 99 is known to nothing but its hint, which names no genre — and it is hidden, so never asked about.
        assert_eq!(answer["unjudged"], serde_json::json!([]));
        assert_eq!(answer["unjudgedCount"], 1);

        // The log line names the slides from the cards and counts the library without naming it.
        let request: crate::recommend::Request = serde_json::from_str(body).unwrap();
        let indexes = state.index.as_ref().unwrap().get(|| ()).await.unwrap().0;
        let line = crate::recommend::summary(&indexes, &request, &answer, true);
        assert!(
            line.starts_with(
                "recommend movies: library 1 (0 unjudged, 1 indexed, 0 embedded, 0 unindexed), owned 1, candidates 4, pool 4 ("
            ),
            "{line}"
        );
        assert!(line.contains(" 1 unjudged, 0 personal), 1 slides; 1. Two "), "{line}");
        assert!(line.contains("fit ") && line.contains("fresh "), "{line}");
        assert!(!line.contains("One"), "a library title is never named: {line}");

        // LOG_IDENTITY off: the slide is named by its type alone, and every other field is unchanged.
        let off = crate::recommend::summary(&indexes, &request, &answer, false);
        assert!(!off.contains("Two"), "the slide's name is an identity field: {off}");
        assert!(off.contains("1. movie "), "named by type alone instead: {off}");
        assert!(off.contains("fit ") && off.contains("fresh "), "everything else is unchanged: {off}");

        // JustWatch's IMDb score rests on TMDB's vote count where the facets hold one. A transient client score on
        // too few votes does not replace it, while a well-counted one may rank this response without being emitted.
        let known = crate::recommend::Knowledge { indexes: &indexes };
        let listed = crate::recommend::Listed {
            key: (den_index::MediaType::Movie, 2),
            imdb_id: None,
            rating: Some(8.0),
            year: None,
        };
        let title = known.title(listed.key, None, Some(&listed));
        assert_eq!((title.rating, title.votes, title.estimated_votes), (Some(8.0), Some(500.0), false));
        let few: crate::recommend::Hint = serde_json::from_str(r#"{"rating":7.2,"votes":18}"#).unwrap();
        let title = known.title((den_index::MediaType::Movie, 99), Some(&few), Some(&listed));
        assert_eq!((title.rating, title.votes, title.estimated_votes), (Some(8.0), Some(200.0), true));
        let enough: crate::recommend::Hint = serde_json::from_str(r#"{"rating":7.2,"votes":180}"#).unwrap();
        let hinted = known.title((den_index::MediaType::Movie, 99), Some(&enough), Some(&listed));
        assert_eq!((hinted.rating, hinted.votes), (Some(7.2), Some(180.0)));
        assert!(answer["slides"]
            .as_array()
            .unwrap()
            .iter()
            .all(|slide| { slide.get("rating").is_none() && slide.get("votes").is_none() }));
    }

    /// Off without `INDEX_QUERIES`, and a malformed or oversized request is a 400.
    #[tokio::test]
    async fn recommend_is_off_unless_configured_and_refuses_a_bad_body() {
        assert_eq!(post(&Arc::new(AppState::for_test(None)), "/recommend", "{}").await.status(), 404);
        let state = index_state("den-atlas-recommend-bad");
        assert_eq!(post(&state, "/recommend", "not json").await.status(), 400);
        let many = format!(
            r#"{{"candidates":[{}]}}"#,
            vec![r#"{"type":"movie","id":1}"#; crate::recommend::MAX_CANDIDATES + 1].join(",")
        );
        assert_eq!(post(&state, "/recommend", &many).await.status(), 400);
    }

    /// The billboard for everyone: one per scope and day, kept by a shared cache until the day is over and tagged so
    /// a deploy drops it; a large first page, and the rest by `skip` from the same ranking. An unknown scope is a
    /// 404, a day that isn't one a 400, and it is off without `INDEX_QUERIES`.
    #[tokio::test]
    async fn recommend_for_everyone_is_a_day_kept_and_paged() {
        let state = index_state("den-atlas-recommend-get");
        let resp = get(&state, "/recommend/home.json?day=1995-07-02").await;
        assert_eq!(resp.status(), 200);
        let policy = resp.headers()[header::CACHE_CONTROL].to_str().unwrap().to_owned();
        assert!(
            policy.starts_with("public, max-age=300, s-maxage=")
                && policy.ends_with("stale-while-revalidate=86400")
        );
        assert_eq!(resp.headers()["cache-tag"], "atlas");
        // Cloudflare's lifetime is the same, and it may hand out yesterday's billboard while atlas is down.
        let edge = resp.headers()["cdn-cache-control"].to_str().unwrap().to_owned();
        let shared = policy.split(", ").find(|d| d.starts_with("s-maxage=")).unwrap();
        assert_eq!(
            edge,
            format!(
                "max-age={}, stale-while-revalidate=86400, stale-if-error=604800",
                &shared["s-maxage=".len()..]
            )
        );
        let answer: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(answer["day"], "1995-07-02");
        assert!(answer["slides"].is_array(), "{answer}");

        // A ranking of 250 kept for a day: pages of 100 from it, and where the next starts until the last.
        let slides: Vec<_> = (1..=250).map(|id| serde_json::json!({"type": "movie", "id": id})).collect();
        billboards().lock().unwrap().insert(
            "series|1995-07-01".to_owned(),
            Arc::new(serde_json::json!({"version": 1, "slides": slides})),
        );
        let page = |skip: usize| {
            let state = Arc::clone(&state);
            async move {
                let resp = get(&state, &format!("/recommend/series.json?day=1995-07-01&skip={skip}")).await;
                serde_json::from_str::<serde_json::Value>(&body_of(resp).await).unwrap()
            }
        };
        let first = page(0).await;
        assert_eq!(first["slides"].as_array().unwrap().len(), BILLBOARD_PAGE);
        assert_eq!((first["slides"][0]["id"].as_u64(), first["next"].as_u64()), (Some(1), Some(100)));
        let last = page(200).await;
        assert_eq!(last["slides"].as_array().unwrap().len(), 50);
        assert!(last["next"].is_null(), "{last}");

        // Only new titles (`fresh=1`) is a ranking of its own, kept apart from the one without it.
        billboards().lock().unwrap().insert(
            "series|1995-07-01|fresh".to_owned(),
            Arc::new(serde_json::json!({"version": 1, "slides": [{"type": "series", "id": 7}]})),
        );
        let resp = get(&state, "/recommend/series.json?day=1995-07-01&fresh=1").await;
        let fresh: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(fresh["slides"], serde_json::json!([{"type": "series", "id": 7}]));
        assert_eq!(page(0).await["slides"].as_array().unwrap().len(), BILLBOARD_PAGE);

        assert_eq!(get(&state, "/recommend/person.json").await.status(), 404);
        assert_eq!(get(&state, "/recommend/service/x.json").await.status(), 404);
        assert_eq!(get(&state, "/recommend/home.json?day=soon").await.status(), 400);
        assert_eq!(get(&Arc::new(AppState::for_test(None)), "/recommend/home.json").await.status(), 404);
    }

    /// The in-process day memo is upstream of the HTTP ETag, so it needs the same canonical policy/region scope.
    /// Distinct preloaded answers make accidental cross-region reuse visible even though today's public age is global.
    #[tokio::test]
    async fn billboard_memo_and_etag_are_scoped_by_policy_and_explicit_region() {
        let state = index_state("den-atlas-recommend-region-key");
        let policy = |region| {
            crate::maturity::Policy::from_query(&format!("maximumAge=12&region={region}"))
                .unwrap()
                .cache_identity()
                .unwrap()
        };
        let day = "1994-11-07";
        billboards().lock().unwrap().insert(
            format!("movies|{day}|{}", policy("FI")),
            Arc::new(serde_json::json!({"version": 1, "slides": [{"type": "movie", "id": 2}]})),
        );
        billboards().lock().unwrap().insert(
            format!("movies|{day}|{}", policy("SE")),
            Arc::new(serde_json::json!({"version": 1, "slides": [{"type": "movie", "id": 3}]})),
        );

        let fi = get(&state, &format!("/recommend/movies.json?day={day}&maximumAge=12&region=fi")).await;
        let fi_etag = fi.headers()[header::ETAG].clone();
        let fi_body: serde_json::Value = serde_json::from_str(&body_of(fi).await).unwrap();
        assert_eq!(fi_body["slides"][0]["id"], 2);
        let se = get(&state, &format!("/recommend/movies.json?day={day}&maximumAge=12&region=SE")).await;
        assert_ne!(se.headers()[header::ETAG], fi_etag);
        let se_body: serde_json::Value = serde_json::from_str(&body_of(se).await).unwrap();
        assert_eq!(se_body["slides"][0]["id"], 3);
    }

    #[test]
    fn a_billboard_scope_is_a_surface_or_one_service() {
        assert_eq!(scope_request("movies"), Some(serde_json::json!({"surface": "movies"})));
        assert_eq!(
            scope_request("service/8"),
            Some(serde_json::json!({"surface": "home", "service": {"id": 8}}))
        );
        assert_eq!(scope_request("service/0"), None);
        assert_eq!(scope_request("everything"), None);
    }

    /// A service channel ranks what its service's lists named and what the client offered, still only of the
    /// surface's types, and a service atlas doesn't carry ranks the client's candidates alone.
    #[tokio::test]
    async fn recommend_on_a_service_shows_only_what_is_on_it() {
        use crate::recommend::{answer, parse_now, Listed, Lists, Request};
        use den_index::MediaType;
        let state = index_state("den-atlas-recommend-service");
        let indexes = state.index.as_ref().unwrap().get(|| ()).await.unwrap().0;
        let slides = |answer: &serde_json::Value| -> Vec<(String, u64)> {
            let slides = answer["slides"].as_array().unwrap().iter();
            slides.map(|s| (s["type"].as_str().unwrap().to_owned(), s["id"].as_u64().unwrap())).collect()
        };
        let now = parse_now("1995-07-01T00:00:00Z").unwrap();
        let lists = Lists {
            popular: vec![vec![Listed {
                key: (MediaType::Movie, 3),
                imdb_id: None,
                rating: None,
                year: None,
            }]],
            ..Lists::default()
        };
        let body = |extra: &str| -> Request {
            serde_json::from_str(&format!(
                r#"{{"library":[{{"type":"movie","id":1,"weight":1}}],"owned":[{{"type":"movie","id":1}}],
                    "candidates":[{{"type":"series","id":4}}]{extra}}}"#
            ))
            .unwrap()
        };
        let channel =
            answer(&indexes, None, &body(r#","service":{"id":8,"country":"FI"}"#), &lists, now, None);
        assert_eq!(slides(&channel), vec![("series".to_owned(), 4), ("movie".to_owned(), 3)], "{channel}");
        assert_eq!(channel["pool"]["personal"], 0);

        let movies =
            answer(&indexes, None, &body(r#","surface":"movies","service":{"id":8}"#), &lists, now, None);
        assert_eq!(slides(&movies), vec![("movie".to_owned(), 3)], "{movies}");

        // A service atlas doesn't carry has no lists (`lists` reads none): the client's candidates alone.
        let unknown = answer(&indexes, None, &body(r#","service":{"id":283}"#), &Lists::default(), now, None);
        assert_eq!(slides(&unknown), vec![("series".to_owned(), 4)], "{unknown}");
    }

    /// A channel asks JustWatch for its own service in its own country only — Trending Everywhere included, so
    /// another service's trending title never reaches it — and a service this install doesn't carry asks nothing.
    #[tokio::test]
    async fn recommend_lists_for_a_channel_read_its_service_alone() {
        use crate::justwatch::{ObjectType, TrendingItem};
        /// Carries Netflix and Disney+, every row of a service naming one title of its own (TMDB id = its package id),
        /// and notes each row asked for as (service, country, sort).
        #[derive(Default)]
        struct Services {
            asked: std::sync::Mutex<Vec<(String, String, String)>>,
        }
        impl Services {
            fn row(&self, provider: &str, country: &str, sort: &str) -> Vec<TrendingItem> {
                crate::util::lock(&self.asked).push((
                    provider.to_owned(),
                    country.to_owned(),
                    sort.to_owned(),
                ));
                let id = if provider == "nfx" { 8 } else { 337 };
                vec![TrendingItem {
                    imdb: format!("tt{id}"),
                    moviedb: Some(id),
                    title: provider.to_owned(),
                    rank: 0,
                    rating: None,
                    year: None,
                    at: None,
                }]
            }
        }
        #[async_trait::async_trait]
        impl crate::justwatch::TrendingSource for Services {
            async fn popular(
                &self,
                provider: &str,
                _: ObjectType,
                country: &str,
                sort: &str,
            ) -> Result<Vec<TrendingItem>, ()> {
                Ok(self.row(provider, country, sort))
            }
            async fn new_titles(
                &self,
                provider: &str,
                _: ObjectType,
                country: &str,
            ) -> Result<Vec<TrendingItem>, ()> {
                Ok(self.row(provider, country, "NEW"))
            }
            async fn packages(&self, _: &str) -> Result<Vec<(i64, String)>, ()> {
                Ok(vec![(8, "nfx".to_owned()), (337, "dnp".to_owned())])
            }
        }
        let read = |body: &str| serde_json::from_str::<crate::recommend::Request>(body).unwrap();
        let config = Config::default_config();
        let keys = |lists: &crate::recommend::Lists| -> Vec<u32> {
            let all = lists.arrivals.iter().chain(&lists.popular).chain(&lists.charts).flatten();
            let mut ids: Vec<u32> = all.chain(&lists.everywhere).map(|l| l.key.1).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };

        let source = Arc::new(Services::default());
        let state = Arc::new(AppState::for_test_with_source(source.clone()));
        let home = crate::recommend::lists(&state, &config, &read(r#"{"surface":"movies"}"#)).await;
        assert_eq!(keys(&home), vec![8, 337]);
        assert!(crate::util::lock(&source.asked).contains(&("dnp".into(), "US".into(), "TRENDING".into())));

        let source = Arc::new(Services::default());
        let state = Arc::new(AppState::for_test_with_source(source.clone()));
        let channel = r#"{"surface":"movies","service":{"id":8,"country":"FI"}}"#;
        let channel = crate::recommend::lists(&state, &config, &read(channel)).await;
        assert_eq!(keys(&channel), vec![8]);
        assert_eq!(channel.everywhere.len(), 1, "Trending Everywhere is Netflix's own trending chart");
        let mut asked = crate::util::lock(&source.asked).clone();
        asked.sort();
        let fi = |sort: &str| ("nfx".to_owned(), "FI".to_owned(), sort.to_owned());
        assert_eq!(asked, vec![fi("NEW"), fi("POPULAR"), fi("TRENDING")]);

        let source = Arc::new(Services::default());
        let state = Arc::new(AppState::for_test_with_source(source.clone()));
        let unknown = crate::recommend::lists(&state, &config, &read(r#"{"service":{"id":283}}"#)).await;
        assert!(keys(&unknown).is_empty() && unknown.arrivals.is_empty() && unknown.popular.is_empty());
        assert!(crate::util::lock(&source.asked).is_empty(), "an unknown service asks JustWatch nothing");
    }

    /// Batch labels, taste scores and suggestions, and how a bad POST is refused.
    #[tokio::test]
    async fn labels_scores_and_suggestions_answer_by_post() {
        let state = index_state("den-atlas-post");
        let json = |body: String| serde_json::from_str::<serde_json::Value>(&body).unwrap();

        let labels = r#"{"titles":[{"type":"movie","id":3},{"type":"movie","id":99}]}"#;
        let labels = json(body_of(post(&state, "/index/labels.json", labels).await).await);
        assert_eq!(labels["labels"][0]["primaryGenre"], "Comedy");
        assert_eq!(labels["labels"][0]["subgenres"][1], serde_json::json!(["Campy/Cult", 0.9]));
        assert_eq!(labels["labels"][1], serde_json::Value::Null);

        let score = r#"{"liked":[{"type":"movie","id":1}],"disliked":[{"type":"movie","id":3}],
                        "candidates":[{"type":"movie","id":2},{"type":"movie","id":3}]}"#;
        let score = json(body_of(post(&state, "/index/score.json", score).await).await);
        assert_eq!(score["space"], "plot");
        assert!(score["scores"][0]["taste"].as_f64().unwrap() > 0.9, "2 sits by the liked 1");
        assert!(
            (score["scores"][1]["dislike"].as_f64().unwrap() - 1.0).abs() < 1e-9,
            "3 is the disliked one"
        );
        let premise = json(
            body_of(post(&state, "/index/score.json", r#"{"space":"premise","candidates":[]}"#).await).await,
        );
        assert_eq!(premise["space"], "premise");

        // Movie 3 is a campy children's comedy, and the seed a bleak crime drama: never suggested beside it.
        let all = r#"{"seeds":[{"type":"movie","id":1}]}"#;
        let all = json(body_of(post(&state, "/index/suggest.json", all).await).await);
        assert_eq!(all["perSeed"][0]["ids"], serde_json::json!([2]));
        let suggest = r#"{"seeds":[{"type":"movie","id":1}],"exclude":[{"type":"movie","id":2}]}"#;
        let suggest = json(body_of(post(&state, "/index/suggest.json", suggest).await).await);
        assert_eq!(suggest["perSeed"][0]["seed"], serde_json::json!({"type": "movie", "id": 1}));
        assert_eq!(suggest["perSeed"][0]["ids"], serde_json::json!([]));
        assert_eq!(suggest["pooled"], serde_json::json!([]));
        // Beside them, the mixed rows: series too, the excluded title still gone.
        let mixed = suggest["perSeed"][0]["mixed"].as_array().unwrap();
        assert_eq!(mixed[..1], [serde_json::json!({"type": "series", "id": 4})]);
        assert!(!mixed.iter().any(|t| t["type"] == "movie" && t["id"] == 2), "{mixed:?}");
        assert_eq!(suggest["pooledMixed"][0], serde_json::json!({"type": "series", "id": 4}));

        // The same seed's mixed row by GET, paged, with each title as a card in the row's order.
        let whole = json(
            body_of(post(&state, "/index/suggest.json", r#"{"seeds":[{"type":"movie","id":1}]}"#).await)
                .await,
        );
        let whole = whole["perSeed"][0]["mixed"].as_array().unwrap().clone();
        let resp = get(&state, "/index/suggest/movie/1.json?limit=200").await;
        assert_eq!(resp.headers()["cache-control"], DATASET_ANSWER);
        let got = json(body_of(resp).await);
        assert_eq!(got["mixed"].as_array().unwrap(), &whole);
        assert_eq!(got["total"], whole.len());
        let cards = got["titles"].as_array().unwrap();
        assert!(!cards.is_empty(), "{got}");
        let carded: Vec<_> = whole.iter().filter(|t| cards.iter().any(|c| c["id"] == t["id"])).collect();
        for (card, title) in cards.iter().zip(carded) {
            assert_eq!((&card["type"], &card["id"]), (&title["type"], &title["id"]));
            assert!(card["title"].is_string(), "{card}");
        }
        let second = json(body_of(get(&state, "/index/suggest/movie/1.json?skip=1&limit=1").await).await);
        assert_eq!(second["mixed"].as_array().unwrap(), &whole[1..2]);
        assert_eq!(get(&state, "/index/suggest/film/1.json").await.status(), 404);

        assert_eq!(post(&state, "/index/labels.json", "not json").await.status(), 400);
        assert_eq!(post(&state, "/index/score.json", r#"{"space":"x","candidates":[]}"#).await.status(), 400);
        assert_eq!(post(&state, "/index/nope.json", "{}").await.status(), 404);
    }

    #[test]
    fn the_log_hides_a_search_query() {
        let uri: axum::http::Uri = "/catalog/movie/den-titles/search=the%20matrix.json".parse().unwrap();
        assert_eq!(loggable_path(&uri), "/catalog/movie/den-titles/search=<query>.json");
        let uri: axum::http::Uri = "/US_nfx/catalog/movie/x/search=q&skip=5.json".parse().unwrap();
        assert_eq!(loggable_path(&uri), "/<config>/catalog/movie/x/search=<query>&skip=5.json");
        let uri: axum::http::Uri = "/catalog/movie/jw-nfx.json".parse().unwrap();
        assert_eq!(loggable_path(&uri), "/catalog/movie/jw-nfx.json");
    }

    #[test]
    fn the_log_keeps_the_profile_policy_and_nothing_else_from_the_query() {
        let uri: axum::http::Uri =
            "/index/rows/movie/subgenre/Heist.json?q=secret&maximumAge=12&unknownRatings=block&kidAudience=child&region=FI&limit=10&day=3"
                .parse()
                .unwrap();
        assert_eq!(
            loggable_path(&uri),
            "/index/rows/movie/subgenre/Heist.json?maximumAge=12&unknownRatings=block&kidAudience=child&region=FI&limit=10"
        );
        let uri: axum::http::Uri = "/catalog/movie/x.json?region=FI%0Aforged".parse().unwrap();
        assert_eq!(loggable_path(&uri), "/catalog/movie/x.json?region=FI0Aforged");
        let uri: axum::http::Uri = "/catalog/movie/x.json?datasetVersion=abc".parse().unwrap();
        assert_eq!(loggable_path(&uri), "/catalog/movie/x.json");
    }

    /// `/health` answers 200 whatever is wrong, by the addon convention. `/ready` is the one a monitor
    /// watches, and it must separate "a capability is gone" from "the rows are a day old" — the distinction
    /// that let facts_unusable sit unnoticed behind a healthy-looking 200.
    #[test]
    fn only_losing_a_capability_is_worth_waking_someone() {
        assert!(loses_a_feature("dataset_unavailable"));
        assert!(loses_a_feature("facts_unusable"));
        assert!(loses_a_feature("rows_unusable"));
        assert!(loses_a_feature("votes_unusable"));
        assert!(loses_a_feature("votes_pending"));
        assert!(!loses_a_feature("stale_catalog"), "older rows are not an outage");
        assert!(!loses_a_feature("catalog_schema_suspect"), "short rows are not an outage");
        assert!(!loses_a_feature("ok"));

        // Every reason health_state can produce is classified: a new one must be considered, not defaulted.
        for (loaded, fresh, suspect, facts, store, rows, votes, pending) in [
            (false, true, false, false, false, false, false, false),
            (true, false, false, false, false, false, false, false),
            (true, true, true, false, false, false, false, false),
            (true, true, false, true, false, false, false, false),
            (true, true, false, false, true, false, false, false),
            (true, true, false, false, false, true, false, false),
            (true, true, false, false, false, false, true, false),
            (true, true, false, false, false, false, false, true),
        ] {
            let (reason, _) =
                health_state(loaded, fresh, suspect, facts, store, rows, votes, pending).expect("degraded");
            assert!(
                loses_a_feature(reason) || matches!(reason, "stale_catalog" | "catalog_schema_suspect"),
                "unclassified reason {reason}"
            );
        }
        assert!(health_state(true, true, false, false, false, false, false, false).is_none());
    }

    /// A corpus no source can order must be REPORTED, and must count as losing a feature.
    ///
    /// This is the one degradation that looks like a working addon: every browse row comes back full,
    /// in tmdb-id order. It shipped once — *La Job* (tv:5) beside *Game of Thrones* — and nothing said a
    /// word, because `votes_of` answered 0 for every title and 0 is a valid vote count.
    #[test]
    fn a_corpus_with_no_vote_counts_is_degraded_and_serious() {
        let (reason, detail) = health_state(true, true, false, false, false, false, true, false)
            .expect("no vote source is degraded");
        assert_eq!(reason, "votes_unusable");
        assert!(detail.contains("tmdb-id order"), "the detail should say what goes wrong: {detail}");
        assert!(loses_a_feature(reason), "den-update must treat it as serious enough to roll back");

        // It ranks below every reason that means rows are missing or empty: a row in the wrong order is
        // still a row.
        assert_eq!(
            health_state(true, true, false, false, false, true, true, false).unwrap().0,
            "rows_unusable"
        );
        assert_eq!(
            health_state(true, true, false, true, false, false, true, false).unwrap().0,
            "facts_unusable"
        );
    }

    /// An unreadable store must be REPORTED, and must count as losing a feature.
    ///
    /// Without this, a store that does not open leaves More Like This ranking on vectors and labels
    /// alone: every request still answers, and answers worse. `den-update` rolls back on its health
    /// probe, so a degradation the probe cannot see is one it cannot roll back from — which is how a
    /// bad deploy stays deployed.
    #[test]
    fn an_unreadable_store_is_degraded_and_serious() {
        let (reason, detail) = health_state(true, true, false, false, true, false, false, false)
            .expect("an unreadable store is degraded");
        assert_eq!(reason, "store_unusable");
        assert!(detail.contains("More Like This"), "the detail should say what is lost: {detail}");
        assert!(loses_a_feature(reason), "den-update must treat it as serious enough to roll back");

        // It ranks BELOW the reasons that mean rows are missing entirely, and above nothing else.
        assert_eq!(
            health_state(false, true, false, false, true, false, false, false).unwrap().0,
            "dataset_unavailable"
        );
        assert_eq!(
            health_state(true, false, false, false, true, false, false, false).unwrap().0,
            "stale_catalog"
        );
    }

    #[test]
    fn percent_decodes_the_search_extra() {
        assert_eq!(percent_decode("the%20matrix"), "the matrix");
        assert_eq!(percent_decode("am%C3%A9lie"), "amélie");
        assert_eq!(percent_decode("100%zz%2"), "100%zz%2");
    }

    /// The blob routes are GONE, and a manifest that still declares the sidecars must not bring them
    /// back — not as a route, and not as a URL in the descriptor. A client that still asks gets the
    /// same 404 as any unknown path, which is the honest answer once the files are not published.
    #[tokio::test]
    async fn the_blob_routes_are_gone_and_the_descriptor_names_no_files() {
        let dir = std::env::temp_dir().join(format!("den-atlas-routes-{}", std::process::id()));
        let state = Arc::new(AppState::for_test(Some(fixture(&dir))));

        // The fixture's manifest declares all six. Every one of their paths is an unknown route.
        for gone in [
            "/labels.json",
            "/labels.json?v=v9",
            "/vectors.bin",
            "/meta.json",
            "/facets.bin",
            "/premise-labels.json",
            "/premise-vectors.bin",
        ] {
            let resp = get(&state, gone).await;
            assert_eq!(resp.status(), 404, "{gone} is still served");
            assert_eq!(body_of(resp).await, r#"{"error":"not_found"}"#, "{gone}");
        }

        // ...and the descriptor points at nothing, so no client learns those paths in the first place.
        let desc = body_of(get(&state, "/dataset.json").await).await;
        assert!(!desc.contains("\"url\""), "the descriptor still advertises a blob URL: {desc}");
        let d: serde_json::Value = serde_json::from_str(&desc).expect("descriptor must be JSON");
        for gone in ["labels", "vectors", "metadata", "premise", "facets"] {
            assert!(d.get(gone).is_none(), "the descriptor still carries {gone}: {desc}");
        }
        // What it does say: the store's own row count and the space its vectors live in.
        assert!(desc.contains("\"count\":1"), "{desc}");
        assert!(desc.contains(r#""embeddingModel":"m""#) && desc.contains(r#""dims":2"#), "{desc}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing dataset must be a 503, not a 200 with nothing in it — the manifest still advertises
    /// the resource, and the app needs to tell "no dataset here" from "an empty dataset".
    #[tokio::test]
    async fn a_missing_dataset_is_unavailable_not_empty() {
        let state = Arc::new(AppState::for_test(None));
        assert_eq!(get(&state, "/dataset.json").await.status(), 503);
    }

    /// The manifest and the descriptor ride out an outage from a cache, and the descriptor revalidates by its
    /// ETag alone: its body moves with the origin and the embed/index flags under an unchanged dataset date, so
    /// an If-Modified-Since against that date would 304 a changed body.
    #[tokio::test]
    async fn the_manifest_and_descriptor_cache_and_revalidate_correctly() {
        let dir = std::env::temp_dir().join(format!("den-atlas-desc-cc-{}", std::process::id()));
        let mut ds = fixture(&dir);
        ds.last_modified = Some("Wed, 01 Jul 2026 00:00:00 GMT".to_owned());
        let state = Arc::new(AppState::for_test(Some(ds)));

        let manifest = get(&state, "/manifest.json").await;
        assert_eq!(
            manifest.headers()["cache-control"],
            "public, max-age=3600, stale-while-revalidate=600, stale-if-error=86400"
        );

        let desc = get(&state, "/dataset.json").await;
        assert_eq!(
            desc.headers()["cache-control"],
            "public, max-age=300, stale-while-revalidate=3600, stale-if-error=86400"
        );
        assert!(desc.headers().get("last-modified").is_none(), "the descriptor carried the dataset's date");
        let etag = desc.headers()["etag"].to_str().unwrap().to_owned();
        let tag = etag.trim_matches('"');
        let (hash, len) = tag.split_once('-').unwrap_or_else(|| panic!("{etag}"));
        assert_eq!(hash.len(), 16, "{etag}");
        assert_eq!(usize::from_str_radix(len, 16).unwrap(), body_of(desc).await.len(), "{etag}");

        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        let since = HttpRequest::builder()
            .uri("/dataset.json")
            .header("if-modified-since", "Fri, 01 Jan 2100 00:00:00 GMT")
            .body(Body::empty())
            .unwrap();
        assert_eq!(handle(State(Arc::clone(&state)), since).await.status(), 200);
        let matching = HttpRequest::builder()
            .uri("/dataset.json")
            .header("if-none-match", etag.as_str())
            .body(Body::empty())
            .unwrap();
        assert_eq!(handle(State(Arc::clone(&state)), matching).await.status(), 304);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/airing/tv/<tmdbId>` end to end: the first request waits for the background pass to fetch the recorded
    /// show, the answer is shared-cacheable and revalidates, the manifest credits TVmaze, and a series that cannot
    /// be resolved to an IMDb id is a cacheable 404.
    #[tokio::test]
    async fn airing_answers_one_series_publicly_and_revalidates() {
        let (base, _) = crate::tvmaze::tests::fake_tvmaze(0, "{}").await;
        let state = Arc::new(AppState {
            tvmaze: Arc::new(crate::tvmaze::Tvmaze::at(&base)),
            ..AppState::for_test(None)
        });
        tokio::spawn(crate::tvmaze::Tvmaze::refresh_forever(Arc::clone(&state.tvmaze)));

        let resp = get(&state, "/airing/tv/259909?imdb=tt33043892").await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["cache-control"], "public, max-age=21600");
        assert_eq!(resp.headers()["access-control-allow-origin"], "*");
        let etag = resp.headers()["etag"].to_str().unwrap().to_owned();
        let body: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(body["source"], "tvmaze");
        assert_eq!(body["service"], "Paramount+");
        assert_eq!(body["status"], "running");

        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        let matching = HttpRequest::builder()
            .uri("/airing/tv/259909?imdb=tt33043892")
            .header("if-none-match", etag.as_str())
            .body(Body::empty())
            .unwrap();
        assert_eq!(handle(State(Arc::clone(&state)), matching).await.status(), 304);

        // Settled answers are kept for days, spread by id: 5 days plus `1396 % 96` = 52 hours, and 5 days plus 2.
        let ended = get(&state, "/airing/tv/1396?imdb=tt0903747").await;
        assert_eq!(ended.status(), 200);
        assert_eq!(ended.headers()["cache-control"], "public, max-age=619200", "ended, nothing dated ahead");
        let unknown = get(&state, "/airing/tv/2?imdb=tt0000001").await;
        assert_eq!(unknown.status(), 404);
        assert_eq!(unknown.headers()["cache-control"], "public, max-age=439200", "TVmaze has no show");

        let unresolved = get(&state, "/airing/tv/259909").await;
        assert_eq!(unresolved.status(), 404, "no dataset and no hint: no IMDb id to ask TVmaze by");
        assert_eq!(unresolved.headers()["cache-control"], "public, max-age=21600");
        assert_eq!(get(&state, "/airing/tv/abc?imdb=tt33043892").await.status(), 404);
        assert_eq!(
            get(&state, "/airing/tv/1?imdb=nm0000001").await.status(),
            404,
            "a hint must be an IMDb title"
        );

        let manifest = body_of(get(&state, "/manifest.json").await).await;
        assert!(manifest.contains("https://www.tvmaze.com"), "{manifest}");

        // The same answers for a whole following in one POST, in the order asked, each with the GET's freshness;
        // a repeat and an invalid id are dropped, and the answer is kept by no cache.
        let batch = post(
            &state,
            "/airing",
            r#"{"series":[{"tmdb":259909,"imdb":"tt33043892"},{"tmdb":1396,"imdb":"tt0903747"},
                {"tmdb":2,"imdb":"tt0000001"},{"tmdb":259909},{"tmdb":0},{"tmdb":7}]}"#,
        )
        .await;
        assert_eq!(batch.status(), 200);
        assert_eq!(batch.headers()["cache-control"], "no-store");
        let batch: serde_json::Value = serde_json::from_str(&body_of(batch).await).unwrap();
        let answers = batch["airing"].as_array().unwrap();
        let shape: Vec<(u64, i64, bool)> = answers
            .iter()
            .map(|a| (a["tmdb"].as_u64().unwrap(), a["maxAge"].as_i64().unwrap(), a["airing"].is_object()))
            .collect();
        assert_eq!(
            shape,
            vec![(259909, 21600, true), (1396, 619200, true), (2, 439200, false), (7, 21600, false)],
            "running, ended, TVmaze has none, and no IMDb id to ask by"
        );
        assert_eq!(answers[0]["airing"], body, "the GET's own answer");
        assert_eq!(post(&state, "/airing", "{}").await.status(), 400);
        let too_many = format!(
            r#"{{"series":[{}]}}"#,
            (1..=513).map(|i| format!(r#"{{"tmdb":{i}}}"#)).collect::<Vec<_>>().join(",")
        );
        assert_eq!(post(&state, "/airing", &too_many).await.status(), 400);
        // With no pass running, a first lookup is still pending after the one shared wait.
        let idle = Arc::new(AppState {
            tvmaze: Arc::new(crate::tvmaze::Tvmaze::at(&base)),
            ..AppState::for_test(None)
        });
        let started = std::time::Instant::now();
        let pending =
            post(&idle, "/airing", r#"{"series":[{"tmdb":1,"imdb":"tt1"},{"tmdb":2,"imdb":"tt2"}]}"#).await;
        assert!(
            started.elapsed() < crate::tvmaze::FIRST_WAIT * 2,
            "one wait for the batch, not one per series"
        );
        assert_eq!(
            body_of(pending).await,
            r#"{"airing":[{"pending":true,"tmdb":1},{"pending":true,"tmdb":2}]}"#
        );
        assert_eq!(
            post(&Arc::new(AppState::for_test(None)), "/airing", r#"{"series":[]}"#).await.status(),
            404
        );
        let off = Arc::new(AppState::for_test(None));
        let resp = get(&off, "/airing/tv/259909?imdb=tt33043892").await;
        assert_eq!(
            (resp.status().as_u16(), &resp.headers()["cache-control"]),
            (404, &"no-store".parse().unwrap())
        );
    }

    /// The manifest is the contract the app reads first; dropping a resource or the country extra
    /// silently removes a feature rather than breaking it.
    #[tokio::test]
    async fn the_manifest_advertises_the_dataset_resource() {
        let dir = std::env::temp_dir().join(format!("den-atlas-mf-{}", std::process::id()));
        let state = Arc::new(AppState::for_test(Some(fixture(&dir))));
        let m = body_of(get(&state, "/manifest.json").await).await;
        assert!(m.contains("\"dataset\""), "the manifest stopped advertising the dataset: {m}");
        assert!(m.contains("catalog"), "{m}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An upstream that always answers, but slowly. The catalog's own test fake lives in that
    /// module; this one exists here because a request deadline can only be seen through `handle`.
    struct SlowSource {
        dwell: std::time::Duration,
    }

    #[async_trait::async_trait]
    impl crate::justwatch::TrendingSource for SlowSource {
        async fn popular(
            &self,
            _p: &str,
            _o: crate::justwatch::ObjectType,
            _c: &str,
            _s: &str,
        ) -> Result<Vec<crate::justwatch::TrendingItem>, ()> {
            tokio::time::sleep(self.dwell).await;
            Ok(vec![crate::justwatch::TrendingItem {
                imdb: "tt1".into(),
                moviedb: Some(42),
                title: "A".into(),
                rank: 0,
                rating: None,
                year: None,
                at: None,
            }])
        }
        async fn new_titles(
            &self,
            p: &str,
            o: crate::justwatch::ObjectType,
            c: &str,
        ) -> Result<Vec<crate::justwatch::TrendingItem>, ()> {
            self.popular(p, o, c, "").await
        }
        async fn packages(&self, _c: &str) -> Result<Vec<(i64, String)>, ()> {
            tokio::time::sleep(self.dwell).await;
            Ok(vec![(8, "nfx".into()), (119, "prv".into()), (1899, "mxx".into()), (531, "pmp".into())])
        }
    }

    /// Local overload must not become a router-wide limit. Liveness and a genuinely cold catalogue row still
    /// answer while both local classes are full; the row then remains cached under the catalogue's own policy.
    #[tokio::test]
    async fn cheap_and_cold_catalog_routes_ignore_local_admission() {
        let mut state = AppState::for_test_with_source(Arc::new(SlowSource {
            dwell: std::time::Duration::from_millis(10),
        }));
        state.admission = crate::admission::Admission::new(1, 0, 1, 0, std::time::Duration::from_secs(1));
        let state = Arc::new(state);
        let cpu_gate = state.admission.gate(crate::admission::Class::Cpu);
        let body_gate = state.admission.gate(crate::admission::Class::Body);
        let _cpu = crate::admission::Gate::acquire(&cpu_gate).await.unwrap();
        let _body = crate::admission::Gate::acquire(&body_gate).await.unwrap();

        assert_eq!(get(&state, "/health").await.status(), StatusCode::OK);
        let cold = get(&state, "/catalog/movie/jw-nfx.json").await;
        assert_eq!(cold.status(), StatusCode::OK);
        assert!(body_of(cold).await.contains("tt1"));
        let warm = get(&state, "/catalog/movie/jw-nfx.json").await;
        assert_eq!(warm.status(), StatusCode::OK);
        assert!(timing_of(&warm).starts_with("cache;desc=hit"));
    }

    /// Answers the first chart and fails every one after, so a test reaches the real
    /// serve-stale-on-error path: a good row cached, then a refresh that fails.
    struct FlakySource {
        charts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::justwatch::TrendingSource for FlakySource {
        async fn popular(
            &self,
            _p: &str,
            _o: crate::justwatch::ObjectType,
            _c: &str,
            _s: &str,
        ) -> Result<Vec<crate::justwatch::TrendingItem>, ()> {
            if self.charts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                return Err(());
            }
            Ok(vec![crate::justwatch::TrendingItem {
                imdb: "tt1".into(),
                moviedb: Some(42),
                title: "A".into(),
                rank: 0,
                rating: None,
                year: None,
                at: None,
            }])
        }
        async fn new_titles(
            &self,
            _p: &str,
            _o: crate::justwatch::ObjectType,
            _c: &str,
        ) -> Result<Vec<crate::justwatch::TrendingItem>, ()> {
            Err(())
        }
        async fn packages(&self, _c: &str) -> Result<Vec<(i64, String)>, ()> {
            Ok(vec![(8, "nfx".into())])
        }
    }

    fn timing_of(resp: &axum::response::Response) -> String {
        resp.headers().get("server-timing").map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default()
    }

    /// Server-Timing names the phase that produced the row — the JustWatch fetch on a miss, the
    /// cache on a hit — and the total either way.
    #[tokio::test]
    async fn a_catalog_row_names_its_phases_in_server_timing() {
        let state = Arc::new(AppState::for_test_with_source(Arc::new(SlowSource {
            dwell: std::time::Duration::ZERO,
        })));
        let t = timing_of(&get(&state, "/catalog/movie/jw-nfx.json").await);
        assert!(t.starts_with("justwatch;dur=") && t.contains(", total;dur="), "{t}");
        let t = timing_of(&get(&state, "/catalog/movie/jw-nfx.json").await);
        assert!(t.starts_with("cache;desc=hit") && t.contains(", total;dur="), "{t}");
        assert!(!t.contains("justwatch"), "a cache hit claimed an upstream fetch: {t}");
    }

    /// X-Den-Degraded marks the stale answer and only that: a fresh row carries none, and the
    /// last-good copy served after a failed refresh says `stale_catalog`, /health's slug for it.
    #[tokio::test]
    async fn a_stale_catalog_answer_says_so_and_a_fresh_one_does_not() {
        let state = Arc::new(AppState {
            // A zero TTL, so the row the first request caches is already due for a refresh.
            catalog: crate::catalog::CatalogState::new(
                Arc::new(FlakySource { charts: Default::default() }),
                std::time::Duration::ZERO,
            ),
            ..AppState::for_test(None)
        });
        let fresh = get(&state, "/catalog/movie/jw-nfx.json").await;
        assert_eq!(fresh.status(), 200);
        assert!(fresh.headers().get(DEGRADED).is_none(), "a fresh row was flagged degraded");

        let stale = get(&state, "/catalog/movie/jw-nfx.json").await;
        assert_eq!(stale.headers().get(DEGRADED).map(|v| v.to_str().unwrap()), Some("stale_catalog"));
        let t = timing_of(&stale);
        assert!(t.contains("justwatch;dur=") && t.contains("cache;desc=stale"), "{t}");
        assert!(body_of(stale).await.contains("tt1"), "the stale answer was not the last-good row");
    }

    /// A source whose charts look like schema breaks, so the /health wiring can be exercised end to
    /// end rather than a step at a time.
    struct SuspectSource {
        age: Option<std::time::Duration>,
    }

    #[async_trait::async_trait]
    impl crate::justwatch::TrendingSource for SuspectSource {
        async fn popular(
            &self,
            _p: &str,
            _o: crate::justwatch::ObjectType,
            _c: &str,
            _s: &str,
        ) -> Result<Vec<crate::justwatch::TrendingItem>, ()> {
            Err(())
        }
        async fn new_titles(
            &self,
            _p: &str,
            _o: crate::justwatch::ObjectType,
            _c: &str,
        ) -> Result<Vec<crate::justwatch::TrendingItem>, ()> {
            Err(())
        }
        async fn packages(&self, _c: &str) -> Result<Vec<(i64, String)>, ()> {
            Err(())
        }
        fn last_schema_break_age(&self) -> Option<std::time::Duration> {
            self.age
        }
    }

    /// The whole chain: source → CatalogState → /health. Asserting `health_body` in isolation and
    /// the source's counter in isolation left the WIRING between them untested — `schema_suspect()`
    /// could return a constant `false` and every test still passed, which is verbatim the failure
    /// the counter's own doc comment says it exists to prevent.
    #[tokio::test]
    async fn a_suspected_schema_break_reaches_health() {
        let dir = std::env::temp_dir().join(format!("den-atlas-hsuspect-{}", std::process::id()));
        // A dataset has to be present, or `dataset_unavailable` outranks and hides the state.
        let health_for = |age| {
            let mut st = AppState::for_test_with_source(Arc::new(SuspectSource { age }));
            st.dataset = Some(fixture(&dir));
            Arc::new(st)
        };

        // Recent: inside the cache TTL, so the short rows are still being served.
        let state = health_for(Some(std::time::Duration::from_secs(60)));
        let body = body_of(get(&state, "/health").await).await;
        assert!(body.contains("catalog_schema_suspect"), "a live schema break never reached /health: {body}");

        // Old: past the TTL, so every affected row has been refetched since and the claim would be
        // stale. A lifetime count would still be reporting it here, for the life of the process.
        let state = health_for(Some(std::time::Duration::from_secs(7 * 3600)));
        let body = body_of(get(&state, "/health").await).await;
        assert!(!body.contains("catalog_schema_suspect"), "an expired schema break still reported: {body}");

        // Never seen.
        let state = health_for(None);
        let body = body_of(get(&state, "/health").await).await;
        assert!(body.contains(r#""status":"ok""#), "{body}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cold burst must end with every row served and cached, however long the queue gets.
    ///
    /// This is the test that was missing when a 20s `REQUEST_DEADLINE` shipped in `handle`. The
    /// catalog takes two permits in sequence and `Semaphore` is FIFO-fair, so completions cluster at
    /// the end of the drain: cutting the queue off part-way discards nearly everything rather than a
    /// proportional slice. At this size the drain is ~45s of upstream work, so reintroducing any
    /// deadline in the 20s range turns all 600 rows into 5xx and leaves the cache empty — which is
    /// worse than the slow answer, because nothing cached means the next wave is equally cold.
    ///
    /// Virtual time (`start_paused`), so 45s of simulated queue costs no wall clock. A deadline
    /// built on `tokio::time::timeout` fires against the same clock, so the mutation is still caught.
    #[tokio::test(start_paused = true)]
    async fn a_cold_burst_is_served_whole_however_long_the_queue_gets() {
        const KEYS: usize = 600;
        let state = Arc::new(AppState::for_test_with_source(Arc::new(SlowSource {
            dwell: std::time::Duration::from_millis(300),
        })));

        let mut set = tokio::task::JoinSet::new();
        for i in 0..KEYS {
            let state = Arc::clone(&state);
            // A distinct country per request, so every one is a distinct cold cache key with its own
            // single-flight gate — the shape that made the queue long in the first place.
            let country = format!("{}{}", (b'A' + (i / 26) as u8) as char, (b'A' + (i % 26) as u8) as char);
            set.spawn(async move {
                let resp = get(&state, &format!("/catalog/movie/jw-trending/country={country}.json")).await;
                let status = resp.status().as_u16();
                (status, body_of(resp).await.contains("tt1"))
            });
        }

        let mut served = 0;
        let mut empty = 0;
        let mut refused = 0;
        while let Some(j) = set.join_next().await {
            match j.unwrap() {
                (200, true) => served += 1,
                (200, false) => empty += 1,
                _ => refused += 1,
            }
        }
        assert_eq!(refused, 0, "{refused} of {KEYS} cold rows were refused instead of served");
        assert_eq!(empty, 0, "{empty} of {KEYS} cold rows came back empty");
        assert_eq!(served, KEYS, "only {served} of {KEYS} cold rows carried titles");
        assert_eq!(state.catalog.cache_len(), KEYS, "the cache did not fill, so the next wave re-fans out");
        assert!(state.catalog.fresh(), "/health went degraded from this server's own queueing");
    }

    async fn get_metrics(state: &Arc<AppState>, auth: Option<&str>) -> axum::response::Response {
        metrics_request(state, Method::GET, auth).await
    }

    async fn metrics_request(
        state: &Arc<AppState>,
        method: Method,
        auth: Option<&str>,
    ) -> axum::response::Response {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        let mut req = HttpRequest::builder().method(method).uri("/metrics");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        handle(State(Arc::clone(state)), req.body(Body::empty()).unwrap()).await
    }

    /// An unknown path and a refused /metrics are the same 404, byte for byte, so a prober cannot
    /// tell a configured-but-refused /metrics from one that does not exist.
    #[tokio::test]
    async fn an_unknown_path_and_a_refused_metrics_are_the_same_404() {
        let mut st = AppState::for_test(None);
        st.metrics_token = Some("s3cret".to_owned());
        let state = Arc::new(st);
        for (what, resp) in [
            ("unknown path", get(&state, "/nope").await),
            ("refused /metrics", get_metrics(&state, Some("Bearer wrong")).await),
        ] {
            assert_eq!(resp.status(), 404, "{what}");
            assert_eq!(resp.headers().get("content-type").unwrap(), "application/json", "{what}");
            assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store", "{what}");
            assert_eq!(body_of(resp).await, r#"{"error":"not_found"}"#, "{what}");
        }
    }

    /// The wildcard origin is on EVERY response, not just those built by a helper that remembered
    /// it. /metrics built its own and went out without one, so a browser saw a CORS failure instead
    /// of the 200 or 404 that was actually sent.
    #[tokio::test]
    async fn every_response_allows_any_origin() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;

        let dir = std::env::temp_dir().join(format!("den-atlas-cors-{}", std::process::id()));
        let mut st = AppState::for_test(Some(fixture(&dir)));
        st.metrics_token = Some("s3cret".to_owned());
        let state = Arc::new(st);
        let send = |method: &str, uri: &str, header: Option<(&str, String)>, body: &'static str| {
            let mut req = HttpRequest::builder().method(method).uri(uri);
            if let Some((k, v)) = header {
                req = req.header(k, v);
            }
            handle(State(Arc::clone(&state)), req.body(Body::from(body)).unwrap())
        };

        let etag = get(&state, "/manifest.json").await.headers()["etag"].to_str().unwrap().to_owned();
        for (what, resp, status) in [
            ("/metrics", get_metrics(&state, Some("Bearer s3cret")).await, 200),
            ("refused /metrics", get_metrics(&state, Some("Bearer wrong")).await, 404),
            ("unknown path", get(&state, "/nope").await, 404),
            ("/health", get(&state, "/health").await, 200),
            ("/dataset.json", get(&state, "/dataset.json").await, 200),
            ("304", send("GET", "/manifest.json", Some(("if-none-match", etag)), "").await, 304),
            ("unconfigured /embed", send("POST", "/embed", None, r#"{"text":"x"}"#).await, 503),
            ("wrong method", send("PUT", "/health", None, "").await, 405),
            ("preflight", send("OPTIONS", "/manifest.json", None, "").await, 204),
        ] {
            assert_eq!(resp.status(), status, "{what}");
            let acao: Vec<_> = resp.headers().get_all("access-control-allow-origin").iter().collect();
            assert_eq!(acao, ["*"], "{what} did not carry exactly one wildcard origin");
            assert_eq!(resp.headers().get("x-content-type-options").unwrap(), "nosniff", "{what}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No token configured means no route, whatever the request carries.
    #[tokio::test]
    async fn metrics_are_off_without_a_token() {
        let state = Arc::new(AppState::for_test(None));
        assert_eq!(get_metrics(&state, None).await.status(), 404);
        assert_eq!(get_metrics(&state, Some("Bearer ")).await.status(), 404);
        assert_eq!(get_metrics(&state, Some("Bearer anything")).await.status(), 404);
    }

    #[tokio::test]
    async fn metrics_refuse_a_wrong_token() {
        let mut st = AppState::for_test(None);
        st.metrics_token = Some("s3cret".to_owned());
        let state = Arc::new(st);
        for auth in
            [None, Some("Bearer wrong!"), Some("Bearer s3cre"), Some("Bearer s3cret2"), Some("s3cret")]
        {
            assert_eq!(get_metrics(&state, auth).await.status(), 404, "{auth:?} was let in");
        }
    }

    #[tokio::test]
    async fn metrics_head_is_empty_and_unsupported_methods_are_concealed_then_405() {
        let mut st = AppState::for_test(None);
        st.metrics_token = Some("s3cret".to_owned());
        let state = Arc::new(st);

        let head = metrics_request(&state, Method::HEAD, Some("Bearer s3cret")).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()[header::CONTENT_TYPE], "text/plain; version=0.0.4; charset=utf-8");
        assert!(body_of(head).await.is_empty(), "HEAD rendered or sent the exposition");

        for method in [Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS] {
            assert_eq!(metrics_request(&state, method.clone(), None).await.status(), StatusCode::NOT_FOUND);
            let refused = metrics_request(&state, method.clone(), Some("Bearer s3cret")).await;
            assert_eq!(refused.status(), StatusCode::METHOD_NOT_ALLOWED, "{method}");
            assert_eq!(refused.headers()[header::ALLOW], "GET, HEAD", "{method}");
        }
    }

    #[tokio::test]
    async fn metrics_answer_the_right_token() {
        let dir = std::env::temp_dir().join(format!("den-atlas-metrics-{}", std::process::id()));
        let mut st = AppState::for_test(Some(fixture(&dir)));
        st.metrics_token = Some("s3cret".to_owned());
        let state = Arc::new(st);

        // Whitespace around the token is trimmed, as every den addon does.
        assert_eq!(get_metrics(&state, Some("Bearer  s3cret ")).await.status(), 200);
        let resp = get_metrics(&state, Some("Bearer s3cret")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-type").unwrap(), "text/plain; version=0.0.4; charset=utf-8");
        let body = body_of(resp).await;
        let build = format!("atlas_build_info{{version=\"{}\"}} 1\n", crate::release_version());
        assert!(body.contains(&build), "{body}");
        assert!(
            body.contains(
                "atlas_dataset_info{dataset_version=\"v9\",taxonomy=\"t\",embedding_model=\"m\"} 1\n"
            ),
            "{body}"
        );
        assert!(body.contains("atlas_dataset_loaded 1\n"), "{body}");
        assert!(body.contains("atlas_dataset_titles 1\n"), "{body}");
        assert!(body.contains("atlas_catalog_cache_writes_total 0\n"), "{body}");
        assert!(body.contains("atlas_catalog_cache_write_bytes_total 0\n"), "{body}");
        assert!(body.contains("atlas_catalog_cache_write_errors_total 0\n"), "{body}");
        assert!(body.contains("atlas_catalog_cache_last_write_milliseconds 0\n"), "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
