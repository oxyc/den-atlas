//! Search answers for `/index/search` and `/index/query`, and the facet lane.

use super::*;

/// Semantic search in one request: embed the query, then the plot index's nearest titles to it — the tvOS
/// app's `semanticSearch` — each with its score, and the mean and standard deviation of the whole scan, so a
/// client can drop what barely stands out from this query's own spread. The error is why den-embed couldn't
/// answer.
pub(super) async fn search_answer(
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
pub(super) async fn query_answer(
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
pub(super) async fn facets_answer(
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
