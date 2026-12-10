//! The `POST /index/…` routes: labels, scores and suggestions for a posted set of titles.

use super::*;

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

pub(super) fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, String> {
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

/// `POST /index/labels|score|suggest` — the questions that name many titles at once. JSON in, JSON out,
/// uncached. Off (404) unless `INDEX_QUERIES` is set; a malformed body is a 400.
pub(super) async fn handle_index_post(state: &Arc<AppState>, rest: &str, req: Request) -> Response {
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
