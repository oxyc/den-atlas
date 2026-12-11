//! The `GET /index/…` questions: neighbours, rows, facets, filters and their answers.

use super::*;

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
                let number = |key: &str, default: usize| {
                    query_param(query, key).and_then(|v| v.parse().ok()).unwrap_or(default)
                };
                let (skip, limit) = (number("skip", 0), number("limit", ROW_PAGE).min(MAX_ROW_PAGE));
                let (ids, total) =
                    label_row(indexes, *media_type, *mood, label, (skip, limit), maturity, |_| true);
                let family = if *mood { "mood" } else { "subgenre" };
                let constraints = [(family.to_owned(), label.clone())];
                serde_json::json!({
                    "ids": ids,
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
                let admitted = indexes.eligibility(&maturity_snapshot);
                let ids: Vec<u32> = plot
                    .nearest_where(*tmdb_id, *media_type, MAX_NEIGHBOUR_K, |id, kind| admitted((kind, id)))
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

/// One page of a mood or subgenre row: the TMDB ids from `skip` on, at most `limit`, and the row's total, with the
/// policy's maturity applied to the whole row before the page is cut. Both `/index/rows/…` and the Stremio taxonomy
/// catalogs (`catalog::handle_taxonomy_catalog`) answer through it, so a label's order and what a policy admits can
/// never differ between them. `page` is `(skip, limit)`; `keep` drops further titles before the page is cut, for a
/// caller that cannot show some (the catalogs, a title with no card to name it).
pub(super) fn label_row(
    indexes: &crate::queries::Indexes,
    media_type: den_index::MediaType,
    mood: bool,
    label: &str,
    page: (usize, usize),
    maturity: crate::maturity::Policy,
    keep: impl Fn((den_index::MediaType, u32)) -> bool,
) -> (Vec<u32>, usize) {
    let (skip, limit) = page;
    let plot = &indexes.plot;
    let maturity_snapshot = indexes.maturity_snapshot(maturity);
    let floor = den_index::DISPLAY_CONFIDENCE_FLOOR;
    let family = if mood { "mood" } else { "subgenre" };
    let kind = if media_type == den_index::MediaType::Tv { "tv" } else { "movie" };
    // The label's whole order, worked out once and shared by every page and every policy
    // (`Indexes::row_order`); maturity is applied to it below, before the page is cut.
    let order = indexes.row_order(format!("{family}|{kind}|{label}"), || {
        let titles = if mood {
            plot.titles_with_mood(label, Some(media_type), floor, 0, indexes.population)
        } else {
            plot.titles_with_subgenre(label, Some(media_type), floor, 0, indexes.population)
        };
        titles.into_iter().map(|(id, kind)| (kind, id)).collect()
    });
    let admitted = indexes.eligibility(&maturity_snapshot);
    let titles = order.iter().copied().filter(|&key| admitted(key) && keep(key));
    (titles.clone().skip(skip).take(limit).map(|(_, id)| id).collect(), titles.count())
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
pub(super) fn index_media_type(type_: &str) -> Option<den_index::MediaType> {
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
pub(super) const SUGGEST_LIMIT: usize = 20;
/// The most titles one POST may name, and the most seeds a suggestion takes (the tvOS app's own cap).
pub(crate) const MAX_TITLES: usize = 500;
pub(crate) const MAX_SEEDS: usize = 8;

pub(super) fn stremio_type(media_type: den_index::MediaType) -> &'static str {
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
pub(super) fn titles_json(titles: &[(u32, den_index::MediaType)]) -> serde_json::Value {
    titles
        .iter()
        .map(|&(id, media_type)| serde_json::json!({ "type": stremio_type(media_type), "id": id }))
        .collect()
}

/// A query-string value as text: `+` is a space there (a browser's URLSearchParams writes one), then `%XX`
/// escapes.
pub(super) fn query_text(query: &str, key: &str) -> String {
    query_param(query, key).map(|v| percent_decode(&v.replace('+', " "))).unwrap_or_default()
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
pub(super) async fn handle_index(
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
pub(super) fn filter_catalog_maturity(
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
