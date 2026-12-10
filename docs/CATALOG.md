# Catalog rows

den-atlas serves Stremio **catalog** rows beside the dataset: per streaming service "Popular on <service>" and
"New on <service>", the aggregated "Trending Everywhere", and with Movie of the Night on, "Leaving <service> Soon"
and "Coming to <service>". The code is `src/catalog.rs` (rows, cache, paging), `src/motn.rs` (Movie of the Night),
`src/tmdbrows.rs` (TMDB's lists) and `src/justwatch.rs` (JustWatch, New rows only). The rows are public and
tokenless, and isolated: an upstream failure degrades to the last good rows or an empty row, never a 5xx, and never
touches the dataset routes.

## Where each row comes from

| Row | Lead | Then |
|---|---|---|
| Popular on <service> | the service's own Top 10 in the country (Movie of the Night) | TMDB `discover/{movie,tv}` with `with_watch_providers=<the service's ids joined by \|>`, `watch_region=<country>`, `with_watch_monetization_types=flatrate`, `sort_by=popularity.desc`, paged as deep as TMDB lists it |
| Trending Everywhere | the selected services' Top 10s ranked together by inverse-rank-sum (Σ 1/(rank+1), so a title charting on several services floats up) | TMDB `trending/{movie,tv}/week`, kept only where TMDB `/{movie,tv}/{id}/watch/providers` says the title streams with a subscription on a selected service in the country, in trending order |
| New on <service> | what was added to the service in the country in the last month, newest first (Movie of the Night `/changes`) | with `JUSTWATCH_NEW_ROWS` on: JustWatch's new titles on the service. Off (the default): nothing, and when Movie of the Night has no fresh additions, the service's **recent releases** from TMDB (`discover` as above, `sort_by=primary_release_date.desc` / `first_air_date.desc`, released by today). The row keeps its name |
| Leaving / Coming | Movie of the Night's next 30 days | — |

What follows a lead leaves out what the lead holds (by IMDb id, or TMDB id). A service's TMDB ids are the
`package_ids` in `catalog.rs`'s table: JustWatch's package ids and TMDB's watch-provider ids are the same numbers, and
TMDB is asked for all of a service's ids at once, so no per-country lookup is needed. JustWatch is asked for nothing
but the New rows: not Popular, not Trending Everywhere, and not its package list unless the New rows are on. Its
terms forbid scraping; the operator of an install decides with `JUSTWATCH_NEW_ROWS`.

## Paging

Stremio pages a catalog with `skip`. A row is built in blocks: block 0 is what a first page shows (five TMDB pages
of a popular or recent list, two of trending), block *n* the same row read *n* blocks deeper. Each block is the whole
row up to its depth, kept under its own cache key, so a page is cut from one consistent list. `metas_page` builds
blocks until the row holds more than `skip` titles or TMDB lists no more, at most three new blocks a request. Past
the row's end the answer is an empty page, which tells a client the row has ended. TMDB serves at most 500 pages of
a list; a popular row ends where TMDB's list does.

## Asking TMDB

Everything goes through den-edge's TMDB proxy (`TMDB_PROXY`); atlas holds no TMDB key. Questions leave one at a
time, 750 ms apart, so the rows and `tmdb.rs`'s sweep stay inside the proxy's per-address allowance together.
A list page is kept for the rows' TTL and a title's services for a day (shared by every country and household), so a
row built again deeper, or for another household, asks only what it lacks. A cold Trending Everywhere costs a
services lookup per trending title; after that only new trending titles are looked up.

TMDB's rules hold: its values only order and filter rows at runtime, never feed an embedding, anything learned or a
prompt, and are kept at most six months (`cache.rs` drops a row past that, on disk or in memory).

## Cache and refresh

Rows are kept in memory and, with `CACHE_DIR`, on disk (`catalog-rows.v1.json`), for `JW_CACHE_TTL_SECS` (6 h).
A row anyone asked for in the last day is refreshed before it expires, so a request never waits on an upstream for
it. A refresh that fails serves the last good row (`X-Den-Degraded: stale_catalog`, `/health` reason
`stale_catalog`); a partial answer (one services lookup failed, say) is served but never cached.

## Movie of the Night budget

The free plan allows 1,000 requests a month; atlas spends at most 30 a UTC day. A pass reads each wanted market's
Top 10 once a day, then each country's additions since its last read (one `/changes` snapshot per country, 25
changes a page, four pages a pass, resumed by cursor), then leaving and coming lists every three days.

Additions are asked as `<service>.subscription`. A plain service id also lists every title to rent or buy on it,
which on Prime Video and Apple TV is most of a country's changes: from October 2026 one week of a country's
additions ran past 30 pages, the snapshots fell further behind each day, and once a snapshot's start was more than
31 days old the API would no longer answer it. With every country's additions older than the seven days a list is
served for, the New rows lost their lead. Now a snapshot the API can no longer answer starts again from the
request, a market that missed reads catches up at most a first look (seven days) back, and reads kept from before
the filter are dropped once on load.

## Response shape

`{ "metas": [ { "id": "tt…" | "tmdb:<id>", "imdb_id": "tt…", "moviedb_id": 123, "type": "movie|series",
"name": "<title>", "poster": "…", "posterPath": "/abc.jpg", "releaseInfo": "1980", "denAt": 1789000000 } ] }`

- `id` is the IMDb id where one is known (the store's, or Movie of the Night's), so a plain Stremio client and
  Cinemeta resolve it; a title atlas knows only by TMDB id is `tmdb:<id>`, which atlas's own `meta` answers, and
  has no `imdb_id`.
- `poster` is metahub by IMDb id, or TMDB's image of `posterPath` for a `tmdb:` title. `posterPath` is TMDB's own
  path, from the dataset or the TMDB list.
- `denAt` (Unix seconds) is when a title arrives on or leaves the service: only Leaving and Coming carry it.
- **The two ids can denote different entities.** TMDB splits an anthology into one show per story where IMDb keeps
  one entry (*Monster: The Lizzie Borden Story* is `moviedb_id` 299939 but `imdb_id` tt13207736, the whole
  anthology). A consumer keying on TMDB ids must take art from `posterPath`, and may fall back to `poster` for films
  only.

## Attribution

The manifest's `denAttribution` credits Movie of the Night with `MOTN_KEY`, TMDB when atlas reads it, and JustWatch
only with `JUSTWATCH_NEW_ROWS` on.
