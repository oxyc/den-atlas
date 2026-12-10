//! The ranking playground: `/playground` and `POST /playground/import.json`.

use super::*;

/// `POST /playground/import.json` — a playground file (`playground::FILE_FORMAT`) read back to the state it
/// holds: `{"state", "query", "removed"}`, where `query` is that state as the page's address carries it and
/// `removed` names the knobs an older file had that no longer exist. A 400 names what it refused. Pure JSON:
/// nothing is ranked, so the indexes are not loaded.
pub(super) async fn handle_playground_import(state: &Arc<AppState>, req: Request) -> Response {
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
pub(super) async fn handle_playground(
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
