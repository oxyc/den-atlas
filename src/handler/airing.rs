//! Series release schedules: `GET /airing/tv/<id>` and `POST /airing`.

use super::*;

/// `GET /airing/tv/<tmdbId>[?imdb=tt…]` — one series' release schedule from TVmaze (`tvmaze.rs`): the same for
/// every household, so it is cached publicly for `tvmaze::max_age` (hours while it can still move, days once it is
/// settled) and revalidated by its ETag. TVmaze is asked by
/// IMDb id: the dataset's own for the TMDB id, else the `imdb` hint. A hint never replaces the dataset's id, and
/// the answer is kept by IMDb id, so a wrong hint can only shape the answer at its own URL.
///
/// A series atlas has never looked up waits briefly (`tvmaze::FIRST_WAIT`) for the background pass. Still pending
/// after that, it is a `404` with `"pending": true` that no cache keeps; a series TVmaze has no show for is a
/// cacheable `404`.
pub(super) async fn handle_airing(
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
pub(super) async fn handle_airing_batch(state: &Arc<AppState>, req: Request) -> Response {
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
