//! Stremio catalogs and metas: `/catalog/…` (title search included) and `/meta/…`.

use super::*;

/// `GET /catalog/{type}/{id}[/{extra}].json`. The optional extra may carry `country=XX` — the region
/// the Den app forwards for an `auto` install. Public, tokenless; an upstream failure degrades to empty
/// rows, never a 5xx, and never touches the dataset.
pub(super) async fn handle_catalog(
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
    if let Some(mood) = crate::stremio::taxonomy_catalog_is_mood(id) {
        return handle_taxonomy_catalog(method, headers, type_, mood, extra, state, maturity).await;
    }
    // A fixed-country config wins; an `auto` config takes the forwarded `country` extra; else default.
    let forwarded = extra_value(extra, "country");
    let country = config.country(forwarded.as_deref(), &state.default_country);
    // Stremio pages with `skip`. Anything unparseable is the first page rather than an error: a row is
    // worth serving whole to a client that asked for it oddly.
    let skip = extra_value(extra, "skip").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let answer = state.catalog.metas_page(id, type_, &country, &config.providers, skip).await;
    // A refresh is what moves the catalog's health, so a change is noticed here as it happens.
    note_health(state);
    match answer {
        Some(r) => {
            // Fresh/stale-good rows cache for an hour, and for a day after that a browser shows the row it has
            // while it asks again — a chart a day old is still the chart; an outage-empty/stale fallback caches
            // briefly so a CDN doesn't pin a broken row past the upstream's recovery.
            let cc = if r.fresh {
                "public, max-age=3600, stale-while-revalidate=86400, stale-if-error=86400"
            } else {
                "public, max-age=60"
            };
            // The phase that produced the row: an upstream refresh (timed), or the cache hit that
            // avoided one — and, when the refresh failed, that the body is the last-good copy.
            let mut timing = match r.upstream {
                Some(d) => format!("upstream;dur={}", ms(d)),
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

/// `GET /catalog/{movie|series}/{den-mood|den-subgenre}/genre=<label>[&skip=<n>].json` — the titles carrying one
/// mood or subgenre, in the order `/index/rows/…` gives them (`index::label_row`: the same order, the same
/// maturity policy), a hundred a page, until the row ends in an empty page.
///
/// The catalogs declare `genre` as REQUIRED, so a stock client always sends one. A request with none — which is
/// how the Den apps, reading every catalog without a service as a browse row, ask — or with a label the labels do
/// not hold, answers no titles: the app drops an empty row, and no label is ever guessed for it. 404 without the
/// index routes (`INDEX_QUERIES`), where the manifest declares neither catalog.
async fn handle_taxonomy_catalog(
    method: &Method,
    headers: &axum::http::HeaderMap,
    type_: &str,
    mood: bool,
    extra: &str,
    state: &Arc<AppState>,
    maturity: crate::maturity::Policy,
) -> Response {
    let started = Instant::now();
    let (Some(media_type), true) = (index_media_type(type_), state.index.is_some()) else {
        return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND);
    };
    let empty = || serve_json(method, headers, r#"{"metas":[]}"#.to_owned(), DATASET_ANSWER, None);
    let Some(label) = extra_value(extra, "genre").map(|label| percent_decode(&label)) else {
        return empty().await;
    };
    let skip = extra_value(extra, "skip").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let indexes = match loaded_indexes(state).await {
        Ok(Some(indexes)) => indexes,
        Ok(None) => return json_response(r#"{"error":"not_found"}"#, StatusCode::NOT_FOUND),
        Err(resp) => return *resp,
    };
    if !indexes.taxonomy().labels(mood).contains(&label) {
        return empty().await;
    }
    let hosts = state.catalog.poster_hosts().clone();
    let answer = move || {
        let has_card = |key| crate::stremio::card_title(&indexes, key).is_some();
        let (ids, _) =
            index::label_row(&indexes, media_type, mood, &label, (skip, MAX_ROW_PAGE), maturity, has_card);
        let items: Vec<crate::justwatch::TrendingItem> = ids
            .into_iter()
            .enumerate()
            .filter_map(|(rank, id)| crate::stremio::catalog_item(&indexes, (media_type, id), rank))
            .collect();
        crate::catalog::render_metas(&items, index::stremio_type(media_type), None, &hosts)
    };
    let body = match state.admission.cpu(answer).await {
        Ok(body) => body,
        Err(crate::admission::RunError::Busy) => return overloaded(crate::admission::Class::Cpu),
        Err(crate::admission::RunError::Failed(e)) => {
            eprintln!("taxonomy catalog failed: {e}");
            return json_response(r#"{"error":"index_failed"}"#, StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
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
    with_timing(resp, &format!("total;dur={}", ms(started.elapsed())))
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
pub(super) async fn handle_meta(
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
