//! `POST /recommend` and the daily billboards under `GET /recommend/<scope>.json`.

use super::*;

/// The most a `/recommend` body may carry: a large library and everything it owns, with room to spare.
const RECOMMEND_BODY: usize = 512 * 1024;

/// `POST /recommend` — the titles a featured surface leads with, ranked (`recommend.rs`). Uncached, and off
/// (404) unless `INDEX_QUERIES` is set, like the other questions that name a library's titles. The install's
/// config decides which services' lists are read when the household has picked none.
pub(super) async fn handle_recommend(state: &Arc<AppState>, config: Config, req: Request) -> Response {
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
pub(super) fn scope_request(scope: &str) -> Option<serde_json::Value> {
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
pub(super) const BILLBOARD_PAGE: usize = 100;

/// `GET /recommend/<scope>.json?day=YYYY-MM-DD&skip=N[&fresh=1]` — the billboard for everyone (`scope_request`), ranked from
/// atlas's own lists as of that day: a page of slides and where the next starts (`next`, absent at the end). Kept by
/// a shared cache until the day is over, and served stale for a day after while it is asked again; `day` is in the
/// address so each day is its own answer. Off (404) unless `INDEX_QUERIES` is set, like the POST.
pub(super) async fn handle_recommend_get(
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

pub(super) fn billboards(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, Arc<serde_json::Value>>> {
    static KEPT: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<serde_json::Value>>>,
    > = std::sync::OnceLock::new();
    KEPT.get_or_init(Default::default)
}

type LibraryKey = (den_index::MediaType, u32);
type LibraryEmbedTask = (LibraryKey, String, String);

/// Every valid memo hit contributes to this request; only the next bounded set of misses costs upstream work.
/// The persisted key contains title identity and the hint digest, never the hint prose itself.
pub(super) fn library_embedding_plan(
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
    // The local job holds a CPU permit for its synchronous stages only: the embedding plan now, the ranking below.
    // Taking the first before any of that work is what keeps an overload wave's refusal at the 100 ms wait rather
    // than seconds of plan building. Neither permit is held across a network await: a slow den-embed or a cold
    // catalogue fetch would otherwise pin one of the gate's few slots and refuse every ranking, search and row
    // request meanwhile. Catalogue routes and catalogue refresh have their own admission.
    let plan_permit = match state.admission.cpu_permit().await {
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
    drop(plan_permit);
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
    let cpu_permit = match state.admission.cpu_permit().await {
        Ok(permit) => permit,
        Err(_) => return Err(Box::new(overloaded(crate::admission::Class::Cpu))),
    };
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
