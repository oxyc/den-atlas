//! `/health` and `/ready`: what is degraded, and whether it costs a feature.

use super::*;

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
/// `dataset_unavailable`; else a failed last catalog refresh ⇒ `stale_catalog`; then a suspected schema break;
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
        Some((
            "stale_catalog",
            "last catalog row refresh (TMDB or JustWatch New rows) failed; serving stale rows",
        ))
    } else if schema_suspect {
        // Ranks below the two above: those mean rows are missing, this means rows are SHORT. It has
        // to be here at all because a partial break is otherwise invisible — a chart that comes back
        // with a fifth of its titles is a successful refresh by every other measure, caches as
        // complete for the full TTL, and serves with an hour of max-age.
        Some((
            "catalog_schema_suspect",
            "a JustWatch New row returned far fewer usable titles than it carried; rows may be short",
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
pub(super) fn health_body(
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

pub(super) fn state_health(state: &AppState) -> Option<(&'static str, &'static str)> {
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

pub(super) fn state_health_body(state: &AppState) -> String {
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

pub(super) fn note_health(state: &AppState) {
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
