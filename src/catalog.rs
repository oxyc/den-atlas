//! Catalog resource (docs/CATALOG.md): per-service "Popular on <service>" and "New on <service>" rows plus the
//! aggregated "Trending Everywhere" row. Public and tokenless — additive to the dataset addon, and isolated: an
//! upstream failure degrades to empty rows and never touches the dataset paths.
//!
//! Where each row comes from:
//! - **Popular on <service>**: the service's own Top 10 (Movie of the Night, `motn.rs`), then TMDB's most popular
//!   titles streaming on it in the country (`tmdbrows.rs`), paged as deep as TMDB lists them.
//! - **Trending Everywhere**: the selected services' Top 10s ranked together, then TMDB's trending titles of the week
//!   that stream on one of them in the country.
//! - **New on <service>**: what was added to the service (Movie of the Night), then — only with
//!   `JUSTWATCH_NEW_ROWS` — JustWatch's new titles. Without it and with no fresh additions, the service's recent
//!   releases from TMDB. JustWatch is asked for nothing else.

use crate::cache::{Lookup, TtlCache};
use crate::justwatch::{ObjectType, TrendingItem, TrendingSource};
use crate::motn::{self, Motn};
use crate::store::MappedStore;
use crate::tmdbrows::{Discover, Order, Rows};
use crate::util::lock;
use den_index::MediaType;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// TMDB poster paths from the dataset's metadata sidecar, by (media type, tmdb id). The media type is half
/// the key because TMDB's film and series id spaces overlap — 95 is Armageddon as a film, Buffy as a series.
type Posters = HashMap<(MediaType, u32), Box<str>>;

#[derive(Debug)]
pub struct Provider {
    pub code: &'static str, // JustWatch package short-code, also the install config's name for the service
    pub id: &'static str,   // Stremio catalog id
    pub name: &'static str, // row title the client renders
    /// Every TMDB watch-provider id this service is known by, most common first — identical to JustWatch's
    /// package ids (verified against both lists). Per-country: Prime is 119 in UY/FI, 9 in the US. TMDB is
    /// asked for any of them, so no per-country lookup is needed.
    pub package_ids: &'static [i64],
    /// The service's id at Movie of the Night (`motn.rs`); empty for one it doesn't list.
    pub motn: &'static str,
}

// Short codes can drift per country; if a row comes back empty, verify against JustWatch's provider
// list for that country. Adding a service = one row here.
// Providers are declared by their **stable JustWatch package ids**, not by short code — because BOTH the code
// and the id are per-country. Amazon Prime Video is `prv`/119 in UY and FI but `amp`/9 in the US (verified
// 2026-07-31), which is how a hardcoded code shipped an empty "Popular on Prime Video" row. TMDB is asked by
// these ids directly. Only JustWatch's New rows (`JUSTWATCH_NEW_ROWS`) resolve the local code, per request from
// `packages(country)`; a service the country doesn't carry resolves to nothing and that row is absent.
//
// `package_ids` lists every id a service is known by, most common first. The first is the primary — it's what
// `denProviderId` publishes for back-compat — and all of them are published as `denProviderIds` so a client
// keying on its own region's id (Den keys on TMDB's, which is the same number) matches whichever applies.
const PROVIDERS: &[Provider] = &[
    Provider { code: "nfx", id: "jw-nfx", name: "Popular on Netflix", package_ids: &[8], motn: "netflix" },
    Provider { code: "mxx", id: "jw-mxx", name: "Popular on HBO Max", package_ids: &[1899], motn: "hbo" },
    Provider {
        code: "prv",
        id: "jw-prv",
        name: "Popular on Prime Video",
        package_ids: &[119, 9],
        motn: "prime",
    },
    Provider { code: "dnp", id: "jw-dnp", name: "Popular on Disney+", package_ids: &[337], motn: "disney" },
    // 531 is Paramount+ in LatAm/EU and is also TMDB's id everywhere; the US splits it into tiers with their
    // own ids and no plain 531, so a client keying on TMDB's 531 still matches while we resolve the local tier.
    Provider {
        code: "pmp",
        id: "jw-pmp",
        name: "Popular on Paramount+",
        package_ids: &[531, 2303, 2616],
        motn: "paramount",
    },
    Provider {
        code: "atp",
        id: "jw-atp",
        name: "Popular on Apple TV+",
        package_ids: &[350, 2552],
        motn: "apple",
    },
    Provider {
        code: "sst",
        id: "jw-sst",
        name: "Popular on SkyShowtime",
        package_ids: &[1773],
        motn: "skyshowtime",
    },
    Provider { code: "hlu", id: "jw-hlu", name: "Popular on Hulu", package_ids: &[15], motn: "hulu" },
    // Services Movie of the Night doesn't list: their rows are TMDB's alone.
    Provider { code: "vip", id: "jw-vip", name: "Popular on Viaplay", package_ids: &[76], motn: "" },
    Provider { code: "tv4", id: "jw-tv4", name: "Popular on TV4 Play", package_ids: &[1944], motn: "" },
    Provider { code: "mp9", id: "jw-mp9", name: "Popular on Movistar Plus+", package_ids: &[2241], motn: "" },
];

pub const NEW_SUFFIX: &str = "-new";

/// The arrivals catalog id for a provider, e.g. "jw-nfx-new".
pub fn new_catalog_id(provider: &Provider) -> String {
    format!("{}{}", provider.id, NEW_SUFFIX)
}

pub const LEAVING_SUFFIX: &str = "-leaving";
pub const COMING_SUFFIX: &str = "-coming";

/// A row of what is about to change on a service, which only Movie of the Night knows (`motn.rs`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Soon {
    Leaving,
    Coming,
}

/// Resolve a leaving or coming catalog id to its provider.
fn resolve_soon<'a>(catalog_id: &str, providers: &[&'a Provider]) -> Option<(&'a Provider, Soon)> {
    let (base, soon) = match (catalog_id.strip_suffix(LEAVING_SUFFIX), catalog_id.strip_suffix(COMING_SUFFIX))
    {
        (Some(base), _) => (base, Soon::Leaving),
        (_, Some(base)) => (base, Soon::Coming),
        _ => return None,
    };
    providers.iter().find(|p| p.id == base && !p.motn.is_empty()).map(|p| (*p, soon))
}

/// Resolve a catalog id to a provider + whether it's the arrivals variant.
pub fn resolve_catalog<'a>(catalog_id: &str, providers: &[&'a Provider]) -> Option<(&'a Provider, bool)> {
    if let Some(base) = catalog_id.strip_suffix(NEW_SUFFIX) {
        return providers.iter().find(|p| p.id == base).map(|p| (*p, true));
    }
    providers.iter().find(|p| p.id == catalog_id).map(|p| (*p, false))
}

pub const TRENDING_ID: &str = "jw-trending";
pub const TRENDING_NAME: &str = "Trending Everywhere";
const STREMIO_TYPES: [&str; 2] = ["movie", "series"];

/// Look up a provider by its JustWatch short-code (for parsing a per-install config). `None` for an
/// unknown code, so a garbled config segment simply drops that provider.
/// How many services the table carries — the ceiling on any install's selection.
#[cfg(test)]
pub fn provider_count() -> usize {
    PROVIDERS.len()
}

pub fn provider_by_code(code: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.code == code)
}

/// The operator-default provider set — the full table, or a subset selected by `JW_PROVIDERS` (codes).
/// Used when no per-install config is supplied. Resolved once (env is effectively static).
pub fn selected_providers() -> &'static [&'static Provider] {
    static SELECTED: OnceLock<Vec<&'static Provider>> = OnceLock::new();
    SELECTED.get_or_init(|| match std::env::var("JW_PROVIDERS") {
        Ok(v) if !v.trim().is_empty() => {
            let codes: Vec<String> =
                v.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
            PROVIDERS.iter().filter(|p| codes.iter().any(|c| c == p.code)).collect()
        }
        _ => PROVIDERS.iter().collect(),
    })
}

pub struct CatalogEntry {
    pub type_: &'static str,
    pub id: String,
    pub name: String,
    /// Locale-neutral row heading, additive to Stremio's required English `name`.
    pub heading: crate::heading::Heading,
    /// Every JustWatch package id this row's service is known by — identical to the TMDB watch-provider ids.
    /// Published on the manifest so a client can associate the row with its own provider directory instead of
    /// parsing the display name. Empty for the aggregate "Trending Everywhere" row, which spans providers.
    pub package_ids: &'static [i64],
}

/// The manifest `catalogs[]` for a given provider set — one per provider × type, plus "Trending
/// Everywhere" × type. Empty when no providers are selected (the feature is off for that install). With `soon` —
/// Movie of the Night on — a service it lists also gets "Leaving <service> Soon" and "Coming to <service>".
pub fn catalog_entries(providers: &[&'static Provider], soon: bool) -> Vec<CatalogEntry> {
    if providers.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((providers.len() + 1) * STREMIO_TYPES.len());
    for t in STREMIO_TYPES {
        // "Trending Everywhere" (the aggregated cross-provider chart) leads, then the per-provider rows.
        out.push(CatalogEntry {
            type_: t,
            id: TRENDING_ID.to_owned(),
            name: TRENDING_NAME.to_owned(),
            heading: crate::heading::Heading::fixed("atlas.catalog.trending_everywhere", TRENDING_NAME),
            package_ids: &[],
        });
        for p in providers {
            let service = p.name.trim_start_matches("Popular on ");
            out.push(CatalogEntry {
                type_: t,
                id: p.id.to_owned(),
                name: p.name.to_owned(),
                heading: crate::heading::Heading::with_args(
                    "atlas.catalog.popular_on",
                    [("service", service)],
                    p.name,
                ),
                package_ids: p.package_ids,
            });
            // "New on <service>" sits next to "Popular on <service>". `name` is derived from the provider's
            // display name so a new service needs only its one PROVIDERS row.
            out.push(CatalogEntry {
                type_: t,
                id: new_catalog_id(p),
                name: format!("New on {service}"),
                heading: crate::heading::Heading::with_args(
                    "atlas.catalog.new_on",
                    [("service", service)],
                    format!("New on {service}"),
                ),
                package_ids: p.package_ids,
            });
            if soon && !p.motn.is_empty() {
                out.push(CatalogEntry {
                    type_: t,
                    id: format!("{}{LEAVING_SUFFIX}", p.id),
                    name: format!("Leaving {service} Soon"),
                    heading: crate::heading::Heading::with_args(
                        "atlas.catalog.leaving_soon",
                        [("service", service)],
                        format!("Leaving {service} Soon"),
                    ),
                    package_ids: p.package_ids,
                });
                out.push(CatalogEntry {
                    type_: t,
                    id: format!("{}{COMING_SUFFIX}", p.id),
                    name: format!("Coming to {service}"),
                    heading: crate::heading::Heading::with_args(
                        "atlas.catalog.coming_to",
                        [("service", service)],
                        format!("Coming to {service}"),
                    ),
                    package_ids: p.package_ids,
                });
            }
        }
    }
    out
}

/// The rendered catalog body plus whether it's freshly-sourced data. `fresh == false` marks a
/// stale-served or empty-degradation body so the handler can shorten its HTTP TTL (don't let a CDN
/// pin an outage-empty row for the full max-age).
pub struct CatalogResponse {
    pub body: String,
    pub fresh: bool,
    /// How long the upstream refresh took, or `None` when the row came straight from the cache.
    pub upstream: Option<Duration>,
    /// The body is the last-good copy from the cache, served because the refresh failed or was partial.
    pub stale: bool,
}

/// How often the refresher looks for rows due, how far into its TTL a row is refreshed, how long a row nobody asks
/// for again is kept fresh, how many rows it keeps track of, and how many it refreshes in one pass.
pub const REFRESH_EVERY: Duration = Duration::from_secs(60);
const REFRESH_AT: f64 = 0.8;
const ASKED_FOR: Duration = Duration::from_secs(24 * 3600);
const ASKED_ROWS: usize = 1_000;
const REFRESHES_PER_PASS: usize = 8;

/// A row someone asked for, as the refresher asks for it again.
#[derive(Clone)]
struct Asked {
    catalog_id: String,
    stremio_type: &'static str,
    country: String,
    providers: Vec<&'static Provider>,
    at: Instant,
}

/// A JustWatch row's cache key; `None` for an id that is neither Trending Everywhere nor one of `providers`' rows.
fn row_key(
    catalog_id: &str,
    stremio_type: &str,
    country: &str,
    providers: &[&'static Provider],
) -> Option<String> {
    let is_trending = catalog_id == TRENDING_ID && !providers.is_empty();
    if !is_trending && resolve_catalog(catalog_id, providers).is_none() {
        return None;
    }
    // The aggregate row is a union over THIS install's selected providers, so the selection is
    // part of what the value is. Without it in the key, whichever install warmed the entry won
    // for the whole TTL: a Netflix-only install's chart was served verbatim to someone who had
    // picked four services, and vice versa — titles they cannot stream. Non-aggregate rows are
    // already one provider, named by catalog_id, so they need nothing extra.
    Some(if is_trending {
        let mut codes: Vec<&str> = providers.iter().map(|p| p.code).collect();
        codes.sort_unstable(); // selection is a set; order must not split the cache
        format!("jw:{}:{}:{}:{}", country, catalog_id, stremio_type, codes.join(","))
    } else {
        // Not `jw:`: a service's row is led by Movie of the Night's list now, so a row kept before isn't this one.
        format!("service:{}:{}:{}", country, catalog_id, stremio_type)
    })
}

/// A union plus whether every provider that was asked actually answered.
struct Aggregate {
    items: Vec<TrendingItem>,
    complete: bool,
}

pub struct CatalogState {
    source: Arc<dyn TrendingSource>,
    cache: TtlCache,
    // Per-key refresh gate (single-flight): coalesces concurrent misses so a cold-cache burst makes one
    // upstream fetch per key, not N. Entries are removed once the last waiter leaves (`InflightSweep`);
    // it used to be insert-only, so it grew a permanent entry per key ever requested.
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// `country -> (packageId -> shortName)`. Both identifiers are per-country, so the local code for a
    /// provider has to be looked up rather than hardcoded. Cached because it changes on the order of months.
    packages: Mutex<HashMap<String, PackageList>>,
    /// When each country's package lookup last failed, so a broken country is not re-asked on every
    /// request. Separate from `packages` because a failure is not an answer to cache — it is a
    /// reason to wait before asking again.
    packages_failed: Mutex<HashMap<String, Instant>>,
    /// How long a rendered row stays fresh — also the window in which a suspected schema break is
    /// still describing rows we are serving.
    ttl: Duration,
    // Whether the most recent upstream refresh succeeded. Starts optimistic (true); every actual fetch
    // attempt flips it (success ⇒ true, failure ⇒ false), while a plain cache hit (no refresh) leaves it
    // as-is. Read by `/health` to report `stale_catalog` (ADDON-02) — distinct from the per-response
    // `fresh` flag, which shortens one row's HTTP TTL.
    last_refresh_ok: AtomicBool,
    /// A PROCESS-WIDE ceiling on simultaneous upstream calls.
    ///
    /// Bounding the fan-out per request is not enough: the caller picks the cache key (country ×
    /// provider subset ≈ 171k of them), so every request is a distinct miss with its own
    /// single-flight gate and nothing coalesces. ~1,000 concurrent GETs still reached ~4,000
    /// simultaneous calls and earned this host a 403 from JustWatch. What upstream cares about is
    /// the total, so that is what has to be capped — the queue is bounded by the request timeout.
    upstream: Arc<tokio::sync::Semaphore>,
    /// TMDB poster paths by (media type, tmdb id), from the dataset's metadata sidecar; `None` where the
    /// release ships none.
    ///
    /// Resident, rather than read from the query indexes that hold the same data: those load after atlas
    /// starts listening, while rows render on a background refresh. A poster that appeared with index
    /// warmth would be worse than one that is simply absent.
    posters: Option<Arc<Posters>>,
    /// The image hosts a meta's `poster` URL points at (`POSTER_IMDB_BASE`, `POSTER_TMDB_BASE`).
    poster_hosts: PosterHosts,
    /// Movie of the Night's kept lists, which lead a service's rows where they exist (`motn.rs`).
    motn: Option<Arc<Motn>>,
    /// TMDB's lists, which follow the leads (`tmdbrows.rs`); `None` without `TMDB_PROXY`, leaving the leads alone.
    tmdb: Option<Arc<Rows>>,
    /// The dataset's store, which names the IMDb id of a title a TMDB list gives by its TMDB id.
    store: Option<Arc<MappedStore>>,
    /// Whether "New on <service>" follows the additions with JustWatch's new titles (`JUSTWATCH_NEW_ROWS`).
    justwatch_new_rows: bool,
    /// Whether TMDB lists more past a row's block, by the block's cache key. Absent (a block kept from before a
    /// restart) reads as more, so a client paging on is answered by building the next block.
    more: Mutex<HashMap<String, bool>>,
    /// The rows asked for lately, which `refresh_due` keeps fresh, by cache key.
    asked: Mutex<HashMap<String, Asked>>,
    /// Whether `refresh_due` is running, so an expired row can be served at once and left to it.
    refreshes_ahead: AtomicBool,
}

/// TMDB pages one block of a popular or recent row reads: five of 20 titles fill a Stremio page of 100.
const DISCOVER_PAGES: u32 = 5;
/// Trending pages one block reads. Most trending titles stream on none of a household's services, and each costs a
/// lookup of where it streams, so a block is smaller.
const TRENDING_PAGES: u32 = 2;
/// Blocks one request may build past what is kept, so a client asking far ahead costs a bounded amount of TMDB.
const BLOCKS_PER_ASK: u32 = 3;
/// How many blocks' `more` answers are remembered before they are forgotten together.
const MORE_KEPT: usize = 4_000;

/// A row of a service, or the aggregate.
#[derive(Clone, Copy)]
enum Row {
    Popular(&'static Provider),
    New(&'static Provider),
    Trending,
}

/// Removes a single-flight gate once nobody is using it.
///
/// The map was insert-only, so it kept one entry per key ever requested for the life of the
/// process — the same unbounded-growth shape as the row cache, just cheaper per entry.
struct InflightSweep<'a> {
    map: &'a Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    key: &'a str,
}

impl Drop for InflightSweep<'_> {
    fn drop(&mut self) {
        let mut map = lock(self.map);
        if let Some(gate) = map.get(self.key) {
            // Two handles = the map's and this task's. Every waiter cloned its own before awaiting,
            // so a key that anyone else still wants counts higher and stays. Cloning goes through
            // this same lock, so no one can join between the count and the removal.
            if Arc::strong_count(gate) <= 2 {
                map.remove(self.key);
            }
        }
    }
}

/// A country's services as JustWatch reports them: `(packageId, shortName)`, shared between the
/// cache and every caller that resolves a provider for that country.
type PackageList = Arc<Vec<(i64, String)>>;

/// Enough to keep a cold cache filling briskly (the default selection is 7 providers, so one
/// aggregate refresh fits inside this), far below anything JustWatch would read as abuse.
const MAX_UPSTREAM_INFLIGHT: usize = 8;

/// How long a country whose package list failed is left alone. Long enough that a sustained outage
/// costs one attempt per country per minute rather than one per request; short enough that a
/// recovered country comes back without a restart.
const FAILED_PACKAGES_TTL: Duration = Duration::from_secs(60);

// The cap is the protection, not a tuning knob: raising it is what earned this host a 403. The
// concurrency tests assert this same number as a literal for the same reason, but a test only
// guards what someone remembers to run — this fails the build.
const _: () = assert!(MAX_UPSTREAM_INFLIGHT <= 8);
// There is deliberately NO deadline on acquiring a permit, and that is a considered trade rather
// than an oversight. A 2s shed was tried and measured worse on every axis that matters: the same
// 100-request cold burst went from 100 rows fresh and cached to 13 fresh, 75 EMPTY and only 8 keys
// cached — and because almost nothing cached, the next wave re-ran the same fan-out, keeping
// sustained pressure on the upstream that the cap exists to protect. Shedding also marked unions
// incomplete from this server's own queueing, so /health reported degraded while nothing upstream
// was wrong.
//
// Waiting is slow exactly once per key: a cold burst is bounded by (keys x latency / permits) and
// every request that waits produces a complete, cached row that the next one gets instantly.

impl CatalogState {
    #[cfg(test)]
    pub(crate) fn cache_len(&self) -> usize {
        self.cache.len()
    }

    #[cfg(test)]
    fn inflight_len(&self) -> usize {
        lock(&self.inflight).len()
    }

    #[cfg(test)]
    fn package_failures(&self) -> usize {
        lock(&self.packages_failed).len()
    }

    pub fn new(source: Arc<dyn TrendingSource>, ttl: Duration) -> Self {
        Self {
            source,
            cache: TtlCache::new(ttl),
            ttl,
            inflight: Mutex::new(HashMap::new()),
            packages: Mutex::new(HashMap::new()),
            packages_failed: Mutex::new(HashMap::new()),
            last_refresh_ok: AtomicBool::new(true),
            upstream: Arc::new(tokio::sync::Semaphore::new(MAX_UPSTREAM_INFLIGHT)),
            motn: None,
            tmdb: None,
            store: None,
            justwatch_new_rows: false,
            more: Mutex::new(HashMap::new()),
            posters: None,
            poster_hosts: PosterHosts::default(),
            asked: Mutex::new(HashMap::new()),
            refreshes_ahead: AtomicBool::new(false),
        }
    }

    /// The same, with TMDB's lists following the leads, its pages kept for the rows' TTL.
    pub fn with_tmdb(self, source: Arc<dyn crate::tmdbrows::RowSource>) -> Self {
        let ttl = self.ttl;
        Self { tmdb: Some(Arc::new(Rows::new(source, ttl))), ..self }
    }

    /// The same, naming the IMDb id of every title the store knows when a TMDB list gives it.
    pub fn with_store(self, store: Arc<MappedStore>) -> Self {
        Self { store: Some(store), ..self }
    }

    /// The same, with "New on <service>" followed by JustWatch's new titles.
    pub fn with_justwatch_new_rows(self, on: bool) -> Self {
        Self { justwatch_new_rows: on, ..self }
    }

    /// Whether atlas asks TMDB for the rows, which the manifest credits.
    pub fn asks_tmdb(&self) -> bool {
        self.tmdb.is_some()
    }

    /// Whether JustWatch is asked for anything, which the manifest credits.
    pub fn asks_justwatch(&self) -> bool {
        self.justwatch_new_rows
    }

    /// The same, with its rows kept in `dir` across restarts (`CACHE_DIR`).
    pub fn kept_in(self, dir: &std::path::Path) -> Self {
        Self { cache: TtlCache::persisted(self.ttl, dir), ..self }
    }

    /// The same, with a service's rows led by Movie of the Night's lists where they are kept.
    pub fn with_motn(self, motn: Arc<Motn>) -> Self {
        Self { motn: Some(motn), ..self }
    }

    /// The same, naming TMDB's poster path beside each meta the dataset holds one for.
    pub fn with_posters(self, posters: Arc<Posters>) -> Self {
        Self { posters: Some(posters), ..self }
    }

    /// The same, with the poster URLs of its metas built on `hosts` instead of the defaults.
    pub fn with_poster_hosts(self, hosts: PosterHosts) -> Self {
        Self { poster_hosts: hosts, ..self }
    }

    /// The hosts this catalog's metas point their posters at, for the other catalogs that draw the same cards.
    pub fn poster_hosts(&self) -> &PosterHosts {
        &self.poster_hosts
    }

    /// Whether the last row refresh (TMDB, or JustWatch's New rows) succeeded — the `/health` freshness signal
    /// (ADDON-02).
    pub fn fresh(&self) -> bool {
        self.last_refresh_ok.load(Ordering::Relaxed)
    }

    pub fn cache_persistence_status(&self) -> crate::cache::CachePersistenceStatus {
        self.cache.persistence_status()
    }

    /// Whether a chart we are STILL SERVING came back looking like a schema break. Distinct from
    /// `fresh()`: a partial break is a successful refresh — the row is short but non-empty, so it
    /// caches as complete and everything else reports healthy.
    ///
    /// Scoped to the cache TTL rather than the process lifetime. A count never clears, so one
    /// transient would leave `/health` saying "rows may be short" in the present tense for weeks,
    /// which makes it a signal to ignore. Within the TTL is exactly the window where a short row is
    /// still being handed out; past it the row has been refetched and the claim would be stale.
    pub fn schema_suspect(&self) -> bool {
        self.source.last_schema_break_age().is_some_and(|age| age < self.ttl)
    }

    /// The `{ "metas": [...] }` body for a catalog id + Stremio type in a given `country`, restricted to
    /// this install's `providers`. `None` (→ 404) for an unknown/unselected id or unknown type.
    /// Otherwise always valid JSON; on a source failure it serves last-good rows, else empty — both
    /// marked `fresh: false` so the handler can cache them briefly.
    ///
    /// Once `refresh_due` runs, a row someone asks for is kept fresh ahead of its expiry, so a request never waits
    /// on an upstream for it: an expired copy is served at once, and the refresher replaces it.
    ///
    /// This is a row's first block; `metas_page` reads deeper.
    pub async fn metas_json(
        &self,
        catalog_id: &str,
        stremio_type: &str,
        country: &str,
        providers: &[&'static Provider],
    ) -> Option<CatalogResponse> {
        let ahead = self.refreshes_ahead.load(Ordering::Relaxed);
        if let (true, Some(obj_type), None) =
            (ahead, ObjectType::from_stremio(stremio_type), resolve_soon(catalog_id, providers))
        {
            if let Some(key) = row_key(catalog_id, stremio_type, country, providers) {
                self.note_asked(&key, catalog_id, obj_type, country, providers);
                if let Lookup::Stale(body) = self.cache.get(&key) {
                    return Some(CatalogResponse { body, fresh: false, upstream: None, stale: true });
                }
            }
        }
        self.fetch_row(catalog_id, stremio_type, country, providers, 0, false).await
    }

    /// The row as deep as `skip` needs: its first block, then each further block TMDB lists, until the row holds
    /// more than `skip` titles or ends. Every block is the whole row up to its depth, so the caller cuts the page at
    /// `skip` from whichever block answers, and every page comes from one consistent list.
    pub async fn metas_page(
        &self,
        catalog_id: &str,
        stremio_type: &str,
        country: &str,
        providers: &[&'static Provider],
        skip: usize,
    ) -> Option<CatalogResponse> {
        let mut answer = self.metas_json(catalog_id, stremio_type, country, providers).await?;
        let Some(key) = row_key(catalog_id, stremio_type, country, providers) else { return Some(answer) };
        let mut block = 0;
        let mut built = 0;
        while metas_len(&answer.body) <= skip && built < BLOCKS_PER_ASK && self.more_after(&key, block) {
            block += 1;
            let Some(deeper) =
                self.fetch_row(catalog_id, stremio_type, country, providers, block, false).await
            else {
                break;
            };
            built += u32::from(deeper.upstream.is_some());
            answer = deeper;
        }
        Some(answer)
    }

    /// Whether TMDB lists more past this block of the row; a block whose answer isn't remembered reads as more.
    fn more_after(&self, key: &str, block: u32) -> bool {
        lock(&self.more).get(&block_key(key, block)).copied().unwrap_or(true)
    }

    fn note_more(&self, block_key: &str, more: bool) {
        let mut kept = lock(&self.more);
        if kept.len() >= MORE_KEPT && !kept.contains_key(block_key) {
            kept.clear();
        }
        kept.insert(block_key.to_owned(), more);
    }

    /// Remember that a row was asked for, so the refresher keeps it fresh for `ASKED_FOR`.
    fn note_asked(
        &self,
        key: &str,
        catalog_id: &str,
        obj_type: ObjectType,
        country: &str,
        providers: &[&'static Provider],
    ) {
        let mut asked = lock(&self.asked);
        if asked.len() >= ASKED_ROWS && !asked.contains_key(key) {
            if let Some(oldest) = asked.iter().min_by_key(|(_, a)| a.at).map(|(k, _)| k.clone()) {
                asked.remove(&oldest);
            }
        }
        let stremio_type = match obj_type {
            ObjectType::Movie => "movie",
            ObjectType::Show => "series",
        };
        asked.insert(
            key.to_owned(),
            Asked {
                catalog_id: catalog_id.to_owned(),
                stremio_type,
                country: country.to_owned(),
                providers: providers.to_vec(),
                at: Instant::now(),
            },
        );
    }

    /// Refresh the asked-for rows that are near expiry (`REFRESH_AT` of the TTL) or have none, at most
    /// `REFRESHES_PER_PASS` of them, one at a time. Rows nobody asked for in `ASKED_FOR` are let go. Returns how many
    /// it refreshed. While JustWatch is being left alone after a refusal a refresh asks nothing (`Backoff`).
    pub async fn refresh_due(&self) -> usize {
        self.refreshes_ahead.store(true, Ordering::Relaxed);
        let due: Vec<Asked> = {
            let mut asked = lock(&self.asked);
            asked.retain(|_, a| a.at.elapsed() < ASKED_FOR);
            let mut due: Vec<(Duration, Asked)> = asked
                .iter()
                .filter_map(|(key, a)| {
                    let age = self.cache.age(key).unwrap_or(Duration::MAX);
                    (age >= self.ttl.mul_f64(REFRESH_AT)).then(|| (age, a.clone()))
                })
                .collect();
            // The oldest first: a row already past its TTL is being served stale.
            due.sort_by_key(|(age, _)| std::cmp::Reverse(*age));
            due.into_iter().take(REFRESHES_PER_PASS).map(|(_, a)| a).collect()
        };
        for row in &due {
            self.fetch_row(&row.catalog_id, row.stremio_type, &row.country, &row.providers, 0, true).await;
        }
        due.len()
    }

    /// One block of a row without keeping rows ahead: read the cache, else build it. `force` builds even over a
    /// fresh block. Block 0 is the row as a first page shows it; block `n` the same row read `n` blocks deeper.
    async fn fetch_row(
        &self,
        catalog_id: &str,
        stremio_type: &str,
        country: &str,
        providers: &[&'static Provider],
        block: u32,
        force: bool,
    ) -> Option<CatalogResponse> {
        let obj = ObjectType::from_stremio(stremio_type)?;
        // Leaving and coming rows are Movie of the Night's alone: read straight from what it keeps, soonest first.
        if let Some((provider, soon)) = resolve_soon(catalog_id, providers) {
            let motn = self.motn.as_ref().filter(|motn| motn.enabled())?;
            motn.want_soon(provider, country);
            let shows = match soon {
                Soon::Leaving => motn.leaving(provider, country),
                Soon::Coming => motn.coming(provider, country),
            };
            let items = motn::trending(&shows.unwrap_or_default(), matches!(obj, ObjectType::Show));
            let body = render_metas(&items, stremio_type, self.posters.as_deref(), &self.poster_hosts);
            return Some(CatalogResponse { body, fresh: true, upstream: None, stale: false });
        }
        let row = if catalog_id == TRENDING_ID && !providers.is_empty() {
            Row::Trending
        } else {
            // None: an unknown id, or not one of this install's selected providers.
            match resolve_catalog(catalog_id, providers)? {
                (provider, true) => Row::New(provider),
                (provider, false) => Row::Popular(provider),
            }
        };
        let key = block_key(&row_key(catalog_id, stremio_type, country, providers)?, block);
        if let Some(motn) = &self.motn {
            match row {
                Row::New(provider) => motn.want_added(provider, country),
                Row::Popular(provider) => motn.want_top(provider, country),
                // The aggregate is led by every selected service's Top 10.
                Row::Trending => providers.iter().for_each(|provider| motn.want_top(provider, country)),
            }
        }
        if let (false, Lookup::Fresh(v)) = (force, self.cache.get(&key)) {
            return Some(CatalogResponse { body: v, fresh: true, upstream: None, stale: false });
        }

        // Single-flight: one refresh per key runs; the rest wait and then hit the warm cache. The std
        // lock is only held to fetch the per-key gate (never across the await).
        let gate = {
            let mut map = lock(&self.inflight);
            Arc::clone(map.entry(key.clone()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))))
        };
        // Declared BEFORE the lock is taken so it drops after it: locals drop in reverse order, and
        // the entry must not be removed while this task still holds the gate.
        let _sweep = InflightSweep { map: &self.inflight, key: &key };
        let _hold = gate.lock().await;
        if let (false, Lookup::Fresh(v)) = (force, self.cache.get(&key)) {
            // Filled while we waited.
            return Some(CatalogResponse { body: v, fresh: true, upstream: None, stale: false });
        }

        let started = Instant::now();
        // `Err` is a JustWatch answer that the country does not carry the service: that row is absent.
        let Ok((fetched, more)) = self.build(row, obj, country, providers, block).await else { return None };

        let upstream = Some(started.elapsed());
        match fetched {
            // Complete: cache it and call it fresh.
            Some(a) if a.complete => {
                let body = render_metas(&a.items, stremio_type, self.posters.as_deref(), &self.poster_hosts);
                self.cache.put(&key, body.clone());
                self.note_more(&key, more);
                self.last_refresh_ok.store(true, Ordering::Relaxed);
                Some(CatalogResponse { body, fresh: true, upstream, stale: false })
            }
            // Partial: better than nothing, but never pinned as the complete union. A stale copy is
            // a COMPLETE union from before, so it wins; otherwise serve this one uncached, so the
            // next request re-checks instead of the row going dead for as long as one provider is.
            Some(a) => {
                self.last_refresh_ok.store(false, Ordering::Relaxed);
                let (body, stale) = match self.cache.get(&key) {
                    Lookup::Fresh(v) | Lookup::Stale(v) => (v, true),
                    Lookup::Miss => (
                        render_metas(&a.items, stremio_type, self.posters.as_deref(), &self.poster_hosts),
                        false,
                    ),
                };
                Some(CatalogResponse { body, fresh: false, upstream, stale })
            }
            // Refresh failed → serve stale if we have it, else an empty list (graceful degradation).
            // Not fresh → the handler uses a short TTL so recovery isn't masked at the CDN, and `/health`
            // reports `stale_catalog`.
            None => {
                self.last_refresh_ok.store(false, Ordering::Relaxed);
                let (body, stale) = match self.cache.get(&key) {
                    Lookup::Fresh(v) | Lookup::Stale(v) => (v, true),
                    Lookup::Miss => {
                        (render_metas(&[], stremio_type, self.posters.as_deref(), &self.poster_hosts), false)
                    }
                };
                Some(CatalogResponse { body, fresh: false, upstream, stale })
            }
        }
    }

    /// One block of a row, and whether TMDB lists more past it. Movie of the Night's list leads (`motn.rs`); what
    /// follows it, less what the lead already holds, comes from TMDB, or for a New row with `JUSTWATCH_NEW_ROWS`
    /// from JustWatch. `Ok(None)` is a refresh that produced nothing; `Err` only a JustWatch answer that the country
    /// does not carry the service.
    async fn build(
        &self,
        row: Row,
        obj: ObjectType,
        country: &str,
        providers: &[&'static Provider],
        block: u32,
    ) -> Result<(Option<Aggregate>, bool), ()> {
        let series = matches!(obj, ObjectType::Show);
        let kept = |list: Option<Vec<motn::Show>>| list.map(|shows| motn::trending(&shows, series));
        let motn = self.motn.as_ref();
        match row {
            Row::Popular(provider) => {
                let lead = kept(motn.and_then(|m| m.top(provider, country))).unwrap_or_default();
                let rest = self.discover(obj, provider, country, Order::Popular, block).await;
                Ok(followed(lead, rest))
            }
            Row::New(provider) => {
                // What was added to the service, newest first.
                let lead = kept(motn.and_then(|m| m.added(provider, country))).unwrap_or_default();
                if self.justwatch_new_rows {
                    // JustWatch's arrivals come back most recently added first; that order is the row, one block.
                    let rest = match self.justwatch_new(provider, obj, country).await? {
                        Some(items) => (items, true, false),
                        None => (Vec::new(), false, false),
                    };
                    return Ok(followed(lead, Some(rest)));
                }
                if !lead.is_empty() {
                    return Ok((Some(Aggregate { items: lead, complete: true }), false));
                }
                // No fresh additions: the service's recent releases stand in, under the same row name.
                Ok(followed(Vec::new(), self.discover(obj, provider, country, Order::Recent, block).await))
            }
            Row::Trending => {
                // The selected services' own Top 10s ranked together: a title charting on several floats up.
                let charts: Vec<Vec<TrendingItem>> = providers
                    .iter()
                    .filter_map(|provider| kept(motn.and_then(|m| m.top(provider, country))))
                    .collect();
                let lead = aggregate_inverse_rank(&charts);
                Ok(followed(lead, self.trending(obj, country, providers, block).await))
            }
        }
    }

    /// TMDB's list of a service's titles in the country, pages 1 to the end of `block`; `None` without TMDB. The
    /// items, whether every page answered, and whether TMDB lists more.
    async fn discover(
        &self,
        obj: ObjectType,
        provider: &Provider,
        country: &str,
        order: Order,
        block: u32,
    ) -> Option<(Vec<TrendingItem>, bool, bool)> {
        let rows = self.tmdb.as_ref()?;
        let today = crate::tmdb::civil((crate::tmdb::now_secs() / 86_400) as i64);
        let query = Discover { obj, providers: provider.package_ids, country, order, today: &today };
        let (mut listed, mut complete, mut total) = (Vec::new(), true, u32::MAX);
        let last = DISCOVER_PAGES * (block + 1);
        let mut page = 1;
        while page <= last && page <= total {
            match rows.discover(query, page).await {
                Ok(answer) => {
                    total = answer.total_pages;
                    listed.extend(answer.titles.iter().cloned());
                }
                Err(()) => {
                    complete = false;
                    break;
                }
            }
            page += 1;
        }
        let more = complete && page <= total.min(crate::tmdbrows::PAGE_CAP);
        Some((self.items(&listed, obj), complete, more))
    }

    /// TMDB's trending titles of the week that stream on one of `providers` in the country, trending pages 1 to the
    /// end of `block`, in TMDB's order; `None` without TMDB. As `discover`.
    async fn trending(
        &self,
        obj: ObjectType,
        country: &str,
        providers: &[&'static Provider],
        block: u32,
    ) -> Option<(Vec<TrendingItem>, bool, bool)> {
        let rows = self.tmdb.as_ref()?;
        let ids: Vec<i64> = providers.iter().flat_map(|p| p.package_ids.iter().copied()).collect();
        let (mut listed, mut complete, mut total) = (Vec::new(), true, u32::MAX);
        let last = TRENDING_PAGES * (block + 1);
        let mut page = 1;
        while page <= last && page <= total {
            let Ok(answer) = rows.trending(obj, page).await else {
                complete = false;
                break;
            };
            total = answer.total_pages;
            for title in &answer.titles {
                match rows.streams_on(obj, title.tmdb, country, &ids).await {
                    Ok(true) => listed.push(title.clone()),
                    Ok(false) => {}
                    // Left out of this build and not pinned: the next refresh asks again.
                    Err(()) => complete = false,
                }
            }
            page += 1;
        }
        let more = complete && page <= total.min(crate::tmdbrows::PAGE_CAP);
        Some((self.items(&listed, obj), complete, more))
    }

    /// TMDB titles as row items: by IMDb id where the store knows one, else as `tmdb:<id>`, which atlas's own meta
    /// answers; ranked in list order.
    fn items(&self, listed: &[crate::tmdbrows::Listed], obj: ObjectType) -> Vec<TrendingItem> {
        let media = match obj {
            ObjectType::Movie => MediaType::Movie,
            ObjectType::Show => MediaType::Tv,
        };
        listed
            .iter()
            .enumerate()
            .map(|(rank, title)| TrendingItem {
                imdb: self
                    .store
                    .as_ref()
                    .and_then(|store| store.imdb_id(media, title.tmdb).map(str::to_owned))
                    .unwrap_or_else(|| format!("tmdb:{}", title.tmdb)),
                moviedb: Some(i64::from(title.tmdb)),
                title: title.title.clone(),
                rank,
                year: title.year,
                at: None,
                poster: title.poster.clone(),
            })
            .collect()
    }

    /// JustWatch's new titles on the service, most recently added first: `Ok(None)` when it could not be asked,
    /// `Err` when the country does not carry the service.
    async fn justwatch_new(
        &self,
        provider: &Provider,
        obj: ObjectType,
        country: &str,
    ) -> Result<Option<Vec<TrendingItem>>, ()> {
        // A code we cannot resolve is a REFRESH failure, not an unknown route: it degrades to stale or empty rather
        // than 404ing a row the manifest advertises, and clears last_refresh_ok on the way.
        let Ok(map) = self.packages_for(country).await else { return Ok(None) };
        // We asked and got an answer: this country simply doesn't carry the service, so the row is absent.
        let code = self.code_in(provider, &map).ok_or(())?;
        // A closed semaphore is "could not ask", the same as a failed package lookup, so it degrades too.
        let Ok(_permit) = self.upstream.acquire().await else { return Ok(None) };
        Ok(self.source.new_titles(&code, obj, country).await.ok())
    }

    /// The country's package list, fetched at most once per call. An empty result (JustWatch down)
    /// is NOT cached — otherwise one outage blanks every row until restart — so callers must resolve
    /// it once and reuse it rather than per provider.
    /// `Err(())` = we could not ask, OR asked and got something we should not believe.
    ///
    /// An empty package list is the second kind. The premise that it means "a small market carrying
    /// nothing" does not hold — every JustWatch country carries Netflix — while everything that
    /// really produces `Ok(vec![])` is a bug or a transient: a 200 with `{}`, `data: null`, a renamed
    /// field, a new monetization enum. `JustWatchClient::packages` already logs that case as a
    /// possible schema change. Caching it pinned the country dead for the process lifetime: 14
    /// provider rows 404ing from a manifest that advertises them, trending permanently stale, only a
    /// restart to clear it. So empties are not cached and not trusted.
    async fn packages_for(&self, country: &str) -> Result<PackageList, ()> {
        if let Some(m) = lock(&self.packages).get(country).cloned() {
            return Ok(m);
        }
        // A country whose lookup could not be COMPLETED is not re-asked for a while. Without this,
        // every request for such a country takes an upstream permit and waits out the full 8s client
        // timeout — one unreachable country starves the cap for every other row, for as long as the
        // traffic lasts. It is also what keeps the catalog path two-phase under load: a country
        // whose package list never caches makes every later request pay for it again.
        //
        // Only that case. An answer we merely disbelieve (an empty list) is handled below without a
        // backoff, because it is cheap to repeat and must recover the moment upstream does.
        if let Some(at) = lock(&self.packages_failed).get(country) {
            if at.elapsed() < FAILED_PACKAGES_TTL {
                return Err(());
            }
        }
        let fetched = {
            // A closed semaphore must not silently proceed UNCAPPED — the bare `let _permit =`
            // bound the Result and ran anyway.
            let Ok(_permit) = self.upstream.acquire().await else {
                return Err(());
            };
            match self.source.packages(country).await {
                Ok(v) => Arc::new(v),
                Err(()) => {
                    self.note_package_failure(country);
                    return Err(());
                }
            }
        };
        if fetched.is_empty() {
            // Deliberately NOT backed off. An empty list means we asked and got a fast, cheap,
            // nonsense answer — it costs a permit for the length of one quick call, not the 8s
            // timeout the backoff exists to stop repeating. And this path is exactly the one that
            // must recover the instant upstream does: pinning it is what left 14 provider rows
            // 404ing until a restart.
            return Err(()); // asked, but the answer is not one to act on
        }
        lock(&self.packages).insert(country.to_owned(), Arc::clone(&fetched));
        // A country can recover; drop the block so the next request after the TTL retries cleanly.
        lock(&self.packages_failed).remove(country);
        Ok(fetched)
    }

    /// Remember that this country's package list just failed, so the next requests degrade
    /// immediately instead of each buying another permit and another 8s wait.
    fn note_package_failure(&self, country: &str) {
        let mut failed = lock(&self.packages_failed);
        // Bounded: countries are validated to two letters, so this cannot exceed 676 entries, but
        // an unbounded map is how the row cache got into trouble. Cheapest possible reclaim — the
        // whole point is that entries are short-lived.
        if failed.len() >= 1024 {
            failed.retain(|_, at: &mut Instant| at.elapsed() < FAILED_PACKAGES_TTL);
        }
        failed.insert(country.to_owned(), Instant::now());
    }

    /// The country-local short code for a provider, or `None` when that country doesn't carry the
    /// service — in which case its row is simply absent rather than wrong.
    ///
    /// There is deliberately NO fallback to `provider.code`. JustWatch does not reject a code it
    /// doesn't recognise — verified live: `packages:["bogus_xyz"]` returns the country's overall
    /// chart, byte-identical to sending no filter — so a stale or mistyped code published the whole
    /// country's chart under one service's name, and because that response is non-empty the
    /// schema-change guard never fired either. (`prv`/119 is already not the US Prime code.)
    ///
    /// An `is_empty` guard here was dead twice over: `packages_for` returns `Err` on an empty list
    /// so this is never called with one, and `find_map` over an empty slice already yields `None`.
    /// Note there is no logging on this path — it runs inside the aggregate loop, so a line here is
    /// a line per provider per request.
    fn code_in(&self, provider: &Provider, map: &[(i64, String)]) -> Option<String> {
        provider
            .package_ids
            .iter()
            .find_map(|id| map.iter().find(|(pid, _)| pid == id).map(|(_, code)| code.clone()))
    }
}

/// A block's cache key: block 0 is the row's own key, which the refresher keeps fresh.
fn block_key(key: &str, block: u32) -> String {
    if block == 0 {
        key.to_owned()
    } else {
        format!("{key}@{block}")
    }
}

/// How many titles a rendered body holds.
fn metas_len(body: &str) -> usize {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["metas"].as_array().map(Vec::len))
        .unwrap_or(0)
}

/// `lead`, then what `rest` holds that the lead doesn't, and whether TMDB lists more. `rest` is a follower's
/// (items, every page answered, more listed); `None` when nothing follows, which leaves the lead as the row.
///
/// A partial follower is served but never pinned: the caller keeps a better stale copy, and otherwise publishes it
/// uncached and not fresh, so the next request asks again. Nothing at all — no lead, and a follower that failed — is a
/// refresh that produced nothing.
fn followed(
    lead: Vec<TrendingItem>,
    rest: Option<(Vec<TrendingItem>, bool, bool)>,
) -> (Option<Aggregate>, bool) {
    match rest {
        None => (Some(Aggregate { items: lead, complete: true }), false),
        Some((items, false, _)) if items.is_empty() && lead.is_empty() => (None, false),
        Some((items, complete, more)) => (Some(Aggregate { items: led_by(lead, items), complete }), more),
    }
}

/// Dedupe by IMDb id and score by Σ 1/(rank+1) across lists, so a title charting on several services
/// outranks one that's #1 on a single service. Deterministic (imdb tiebreak). Top 100.
pub fn aggregate_inverse_rank(lists: &[Vec<TrendingItem>]) -> Vec<TrendingItem> {
    use std::collections::HashMap;
    let mut score: HashMap<&str, f64> = HashMap::new();
    let mut repr: HashMap<&str, &TrendingItem> = HashMap::new();
    for list in lists {
        for it in list {
            *score.entry(it.imdb.as_str()).or_insert(0.0) += 1.0 / (it.rank as f64 + 1.0);
            repr.entry(it.imdb.as_str()).or_insert(it);
        }
    }
    let mut ranked: Vec<(&str, f64)> = score.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.cmp(b.0))
    });
    ranked
        .into_iter()
        .take(100)
        .enumerate()
        .map(|(i, (imdb, _))| {
            let r = repr[imdb];
            TrendingItem {
                imdb: r.imdb.clone(),
                moviedb: r.moviedb,
                title: r.title.clone(),
                rank: i,
                year: r.year,
                at: r.at,
                poster: r.poster.clone(),
            }
        })
        .collect()
}

/// `lead`, then what `rest` holds that `lead` doesn't — by IMDb id, or by TMDB id, since a TMDB list names a
/// title the store doesn't know as `tmdb:<id>` — ranked afresh.
fn led_by(lead: Vec<TrendingItem>, rest: Vec<TrendingItem>) -> Vec<TrendingItem> {
    let mut items = lead;
    for item in rest {
        let held =
            |h: &TrendingItem| h.imdb == item.imdb || (h.moviedb.is_some() && h.moviedb == item.moviedb);
        if !items.iter().any(held) {
            items.push(item);
        }
    }
    for (rank, item) in items.iter_mut().enumerate() {
        item.rank = rank;
    }
    items
}

/// `body` from `skip` on, as Stremio pages a catalog.
///
/// A row that ignored `skip` answered its whole first page to every ask, so a client paging on scroll was
/// handed the titles it already had, over and over, with nothing to say the row had ended. `metas_page` reads a
/// row as deep as `skip` needs; past its end this answers an empty page — which is exactly what tells a client
/// there is no more. A body that will not parse is served as it is: paging is not worth an error.
pub fn page_of(body: &str, skip: usize) -> String {
    if skip == 0 {
        return body.to_owned();
    }
    let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(body) else {
        return body.to_owned();
    };
    if let Some(metas) = parsed.get_mut("metas").and_then(|m| m.as_array_mut()) {
        metas.drain(..skip.min(metas.len()));
    }
    parsed.to_string()
}

/// The image hosts a meta's `poster` URL points at. `imdb_base` is joined with `/<imdb id>/img` (Metahub's
/// layout, Cinemeta's own source); `tmdb_base` with a TMDB poster path (`/abc.jpg`). Both carry no trailing slash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PosterHosts {
    pub imdb_base: String,
    pub tmdb_base: String,
}

impl Default for PosterHosts {
    fn default() -> Self {
        Self {
            imdb_base: "https://images.metahub.space/poster/medium".to_owned(),
            tmdb_base: "https://image.tmdb.org/t/p/w342".to_owned(),
        }
    }
}

impl PosterHosts {
    /// The defaults, with either base replaced by the value given (`POSTER_IMDB_BASE`, `POSTER_TMDB_BASE`).
    pub fn with_overrides(imdb_base: Option<&str>, tmdb_base: Option<&str>) -> Self {
        let base = |given: Option<&str>, default: String| {
            given.map_or(default, |v| v.trim_end_matches('/').to_owned())
        };
        let defaults = Self::default();
        Self {
            imdb_base: base(imdb_base, defaults.imdb_base),
            tmdb_base: base(tmdb_base, defaults.tmdb_base),
        }
    }
}

/// TMDB's poster path for one item, where the dataset holds one for that exact title. The media type is half
/// the key: TMDB's movie and TV id spaces overlap, so id 95 is Armageddon as a film and Buffy as a series.
fn poster_path(
    posters: Option<&Posters>,
    media_type: Option<MediaType>,
    moviedb: Option<i64>,
) -> Option<&str> {
    let id = u32::try_from(moviedb?).ok()?;
    Some(posters?.get(&(media_type?, id))?.as_ref())
}

/// Render items as Stremio catalog metas. `id` is the IMDb id (a plain Stremio client + Cinemeta resolve
/// the detail page from it), or `tmdb:<id>` for a title known only by its TMDB id, which atlas's own meta
/// answers; `imdb_id` + `moviedb_id` are the extra keys the Den app maps rows through (it bridges everything
/// via TMDB — an item without `moviedb_id` won't render there). Poster is metahub-by-IMDb (Cinemeta's own
/// source), or TMDB's image of the poster path a TMDB list gave.
///
/// A title listed a second time under another IMDb id with the same TMDB id is dropped, the first (higher
/// ranked) row kept. The sources dedupe by IMDb id, but JustWatch can carry one show under two IMDb ids
/// (TMDB 332910 as tt44847531 and tt9280400), and the Den app, which keys rows by TMDB id, crashed on the pair.
pub fn render_metas(
    items: &[TrendingItem],
    stremio_type: &str,
    posters: Option<&Posters>,
    hosts: &PosterHosts,
) -> String {
    let media_type = match stremio_type {
        "movie" => Some(MediaType::Movie),
        "series" => Some(MediaType::Tv),
        _ => None,
    };
    let mut listed = std::collections::HashSet::new();
    let metas: Vec<serde_json::Value> = items
        .iter()
        .filter(|it| it.moviedb.is_none_or(|tmdb| listed.insert(tmdb)))
        .map(|it| {
            let mut m = serde_json::json!({ "id": it.imdb, "type": stremio_type, "name": it.title });
            // TMDB's own path for the same title: the dataset's, else the one the TMDB list gave.
            let path = poster_path(posters, media_type, it.moviedb).or(it.poster.as_deref());
            if it.imdb.starts_with("tt") {
                m["imdb_id"] = serde_json::json!(it.imdb);
                // Metahub stays the art beside `posterPath`: the dataset carries most films but a minority of
                // series, and a client prefers `posterPath` and falls back to this.
                m["poster"] = serde_json::json!(format!("{}/{}/img", hosts.imdb_base, it.imdb));
            } else if let Some(path) = path {
                // A title atlas knows only by its TMDB id (`tmdb:<id>`) has no metahub art.
                m["poster"] = serde_json::json!(format!("{}{path}", hosts.tmdb_base));
            }
            if let Some(tmdb) = it.moviedb {
                m["moviedb_id"] = serde_json::json!(tmdb);
            }
            if let Some(path) = path {
                m["posterPath"] = serde_json::json!(path);
            }
            // Original release year → the card year (Stremio `releaseInfo`; the app reads its first 4 digits).
            if let Some(year) = it.year {
                m["releaseInfo"] = serde_json::json!(year.to_string());
            }
            // When it arrives on the service, or leaves it — Unix seconds, and only the leaving and coming
            // charts carry one. Movie of the Night is the only source for it: TMDB has no arrival date at all,
            // so without this a "Coming soon" card can say nothing more precise than "soon".
            if let Some(at) = it.at {
                m["denAt"] = serde_json::json!(at);
            }
            m
        })
        .collect();
    serde_json::json!({ "metas": metas }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmdbrows::fake::{listed, Fake as Tmdb};
    use crate::tmdbrows::Listed;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::task::JoinSet;

    #[test]
    fn a_kept_list_leads_a_row_and_justwatch_follows_without_repeats() {
        let led =
            led_by(vec![item("tt2", "Top", 0)], vec![item("tt1", "Other", 0), item("tt2", "Top again", 1)]);
        assert_eq!(
            led.iter().map(|i| (i.imdb.as_str(), i.rank)).collect::<Vec<_>>(),
            vec![("tt2", 0), ("tt1", 1)]
        );
    }

    fn item(imdb: &str, title: &str, rank: usize) -> TrendingItem {
        TrendingItem {
            imdb: imdb.into(),
            // One TMDB id per IMDb id (tt1 → 42), so distinct test titles stay distinct to the TMDB dedupe.
            moviedb: imdb.trim_start_matches("tt").parse::<i64>().ok().map(|n| 41 + n),
            title: title.into(),
            rank,
            year: None,
            at: None,
            poster: None,
        }
    }

    /// A catalog whose New rows follow the additions with JustWatch's, the one row that still asks it.
    fn jw_state(source: Arc<dyn TrendingSource>, ttl: Duration) -> CatalogState {
        CatalogState::new(source, ttl).with_justwatch_new_rows(true)
    }

    struct Fake {
        data: Vec<TrendingItem>,
        calls: AtomicUsize,
        fail_after: usize, // Ok for the first `fail_after` calls, then Err
        /// Records which arm the router picked, so a test can prove "-new" reaches `new_titles`.
        new_calls: AtomicUsize,
        /// Fail the package lookup, and count how often it is asked.
        no_packages: AtomicBool,
        package_calls: AtomicUsize,
        /// Answer the package lookup successfully with an EMPTY list (a small market).
        empty_packages: std::sync::atomic::AtomicBool,
        /// Fail `popular` for every provider after the first — a partial aggregate.
        popular_ok_first_only: bool,
        /// Observe how many upstream calls are in flight at once, and the high-water mark.
        live: AtomicUsize,
        peak: AtomicUsize,
        /// Hold each call so overlap is observable, and for how long.
        dwell: bool,
        dwell_ms: u64,
    }
    impl Fake {
        /// Bracket a call so `peak` records the high-water mark of simultaneous upstream work.
        async fn tracked<T>(&self, f: impl std::future::Future<Output = T>) -> T {
            let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            if self.dwell {
                tokio::time::sleep(Duration::from_millis(self.dwell_ms)).await;
            }
            let out = f.await;
            self.live.fetch_sub(1, Ordering::SeqCst);
            out
        }

        fn answer(&self) -> Result<Vec<TrendingItem>, ()> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n >= self.fail_after {
                Err(())
            } else {
                Ok(self.data.clone())
            }
        }
    }
    #[async_trait]
    impl TrendingSource for Fake {
        async fn popular(
            &self,
            _p: &str,
            _o: ObjectType,
            _country: &str,
            _sort: &str,
        ) -> Result<Vec<TrendingItem>, ()> {
            if self.popular_ok_first_only && self.calls.load(Ordering::SeqCst) > 0 {
                self.calls.fetch_add(1, Ordering::SeqCst);
                return Err(());
            }
            self.tracked(async { self.answer() }).await
        }
        async fn new_titles(
            &self,
            _p: &str,
            _o: ObjectType,
            _country: &str,
        ) -> Result<Vec<TrendingItem>, ()> {
            self.new_calls.fetch_add(1, Ordering::SeqCst);
            self.tracked(async { self.answer() }).await
        }
        /// Mirrors a real country list: Prime is 119 here (as in UY/FI), never 9.
        async fn packages(&self, _country: &str) -> Result<Vec<(i64, String)>, ()> {
            self.package_calls.fetch_add(1, Ordering::SeqCst);
            if self.no_packages.load(Ordering::SeqCst) {
                return Err(());
            }
            if self.empty_packages.load(Ordering::SeqCst) {
                return Ok(Vec::new()); // asked, answered, this market carries nothing
            }
            let _t = self.tracked(async {}).await;
            Ok(vec![(8, "nfx".into()), (119, "prv".into()), (1899, "mxx".into()), (531, "pmp".into())])
        }
    }

    fn state(data: Vec<TrendingItem>, ttl: Duration, fail_after: usize) -> CatalogState {
        jw_state(Arc::new(fake(data, fail_after, false)), ttl)
    }

    fn fake(data: Vec<TrendingItem>, fail_after: usize, no_packages: bool) -> Fake {
        Fake {
            data,
            calls: AtomicUsize::new(0),
            fail_after,
            new_calls: AtomicUsize::new(0),
            no_packages: AtomicBool::new(no_packages),
            package_calls: AtomicUsize::new(0),
            empty_packages: std::sync::atomic::AtomicBool::new(false),
            popular_ok_first_only: false,
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            dwell: false,
            dwell_ms: 30,
        }
    }

    #[tokio::test]
    async fn renders_provider_row() {
        let s = state(vec![item("tt1", "A", 0)], Duration::from_secs(3600), usize::MAX);
        let r = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await.unwrap();
        assert!(r.fresh);
        assert!(r.body.contains(r#""id":"tt1""#));
        assert!(r.body.contains(r#""imdb_id":"tt1""#));
        assert!(r.body.contains(r#""moviedb_id":42"#), "emits moviedb_id so the Den app can map the row");
        assert!(r.body.contains(r#""type":"movie""#));
        assert!(r.body.contains("images.metahub.space/poster/medium/tt1/img"));
    }

    /// The web draws TMDB art where the dataset has it and metahub where it doesn't. Both keys therefore
    /// have to travel: the sidecar covers most films but only a minority of series, so a row that dropped
    /// `poster` in favour of `posterPath` would lose the art for half the series on a service page.
    #[test]
    fn a_meta_names_tmdbs_poster_path_where_the_dataset_holds_one() {
        let mut posters: Posters = HashMap::new();
        posters.insert((MediaType::Movie, 42), "/abc.jpg".into());
        let hosts = PosterHosts::default();
        let body = render_metas(&[item("tt1", "A", 0)], "movie", Some(&posters), &hosts);
        assert!(body.contains(r#""posterPath":"/abc.jpg""#));
        assert!(body.contains("images.metahub.space/poster/medium/tt1/img"), "metahub stays the fallback");

        // TMDB's film and series ids overlap — 95 is Armageddon and Buffy — so the media type is half the key.
        let series = render_metas(&[item("tt1", "A", 0)], "series", Some(&posters), &hosts);
        assert!(!series.contains("posterPath"), "a film's poster must not be claimed for a series id");

        // No sidecar, no claim: the row is exactly what it was before this existed.
        assert!(!render_metas(&[item("tt1", "A", 0)], "movie", None, &hosts).contains("posterPath"));
    }

    /// The image hosts are an operator's choice: the defaults are the ones atlas has always named, a configured
    /// base replaces its host (a trailing slash does not double), and a title known only by its TMDB id is drawn
    /// from the TMDB base.
    #[test]
    fn poster_hosts_default_to_the_public_ones_and_can_be_replaced() {
        let defaults = PosterHosts::default();
        assert_eq!(PosterHosts::with_overrides(None, None), defaults);

        let hosts = PosterHosts::with_overrides(
            Some("https://img.example.test/p/"),
            Some("https://tmdb.example.test/w500"),
        );
        assert_eq!(hosts.imdb_base, "https://img.example.test/p");

        let mut posters: Posters = HashMap::new();
        posters.insert((MediaType::Movie, 42), "/abc.jpg".into());
        let by_imdb = render_metas(&[item("tt1", "A", 0)], "movie", Some(&posters), &hosts);
        assert!(by_imdb.contains(r#""poster":"https://img.example.test/p/tt1/img""#), "{by_imdb}");
        assert!(!by_imdb.contains("metahub"), "{by_imdb}");

        let tmdb_only = TrendingItem { moviedb: Some(42), ..item("tmdb:42", "A", 0) };
        let by_tmdb = render_metas(&[tmdb_only], "movie", Some(&posters), &hosts);
        assert!(by_tmdb.contains(r#""poster":"https://tmdb.example.test/w500/abc.jpg""#), "{by_tmdb}");
        assert!(!by_tmdb.contains("image.tmdb.org"), "{by_tmdb}");
    }

    /// The date is what a "coming" row is for: without it a card can only say "soon", and the row can only be
    /// shown in whatever order it arrived in. A popularity chart has no date and must not invent one.
    #[test]
    fn a_meta_names_when_it_arrives_where_the_chart_knows() {
        let dated = TrendingItem { at: Some(1_789_000_000), ..item("tt1", "A", 0) };
        let hosts = PosterHosts::default();
        assert!(render_metas(&[dated], "series", None, &hosts).contains(r#""denAt":1789000000"#));
        assert!(!render_metas(&[item("tt1", "A", 0)], "series", None, &hosts).contains("denAt"));
    }

    /// Without this a client paging on scroll was handed the same first page forever, since the row ignored
    /// `skip` entirely — an endless list of titles it already had, and no way to learn the row had ended.
    #[test]
    fn a_row_pages_with_skip_and_ends_rather_than_repeating() {
        let body =
            render_metas(&[item("tt1", "A", 0), item("tt2", "B", 1)], "movie", None, &PosterHosts::default());
        assert_eq!(page_of(&body, 0), body, "the first page is the row itself, untouched");

        let second = page_of(&body, 1);
        assert!(!second.contains(r#""id":"tt1""#), "what the client already has is not sent again");
        assert!(second.contains(r#""id":"tt2""#));

        // Past the end is an empty page, which is what stops a client rather than repeating the row.
        assert!(page_of(&body, 2).contains(r#""metas":[]"#));
        assert!(page_of(&body, 99).contains(r#""metas":[]"#), "a skip beyond the row is empty, not a panic");
    }

    /// JustWatch carried TMDB 332910 under two IMDb ids in one row, and the Den app, keying rows by TMDB id,
    /// crashed on launch. The higher-ranked row is kept; a row with no TMDB id is never merged with another.
    #[test]
    fn a_title_listed_under_two_imdb_ids_appears_once() {
        let twin = TrendingItem { moviedb: Some(332_910), ..item("tt44847531", "A Killer Story", 0) };
        let again = TrendingItem { moviedb: Some(332_910), ..item("tt9280400", "A Killer Story", 1) };
        let unmapped = TrendingItem { moviedb: None, ..item("tt3", "C", 2) };
        let unmapped_too = TrendingItem { moviedb: None, ..item("tt4", "D", 3) };
        let body = render_metas(
            &[twin, again, item("tt2", "B", 4), unmapped, unmapped_too],
            "series",
            None,
            &PosterHosts::default(),
        );
        let ids: Vec<String> = serde_json::from_str::<serde_json::Value>(&body).unwrap()["metas"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["tt44847531", "tt2", "tt3", "tt4"]);
    }

    #[tokio::test]
    async fn unknown_id_or_type_is_none() {
        let s = state(vec![], Duration::from_secs(3600), usize::MAX);
        assert!(s.metas_json("bogus", "movie", "US", selected_providers()).await.is_none());
        assert!(s.metas_json("jw-nfx-new", "audiobook", "US", selected_providers()).await.is_none());
    }

    #[tokio::test]
    async fn source_failure_degrades_to_empty_and_not_fresh() {
        let s = state(vec![item("tt1", "A", 0)], Duration::from_secs(3600), 0); // fail immediately
        let r = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await.unwrap();
        assert_eq!(r.body, r#"{"metas":[]}"#);
        assert!(!r.fresh, "empty degradation must be marked not-fresh for a short HTTP TTL");
    }

    #[tokio::test]
    async fn serves_stale_on_refresh_error() {
        // ttl=0 → the first put is immediately stale, so the 2nd call refreshes and (source now failing)
        // must return the stale last-good rows rather than going empty.
        let s = state(vec![item("tt1", "A", 0)], Duration::ZERO, 1); // Ok once, then Err
        let first = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await.unwrap();
        assert!(first.body.contains(r#""id":"tt1""#));
        let second = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await.unwrap();
        assert_eq!(second.body, first.body, "stale value served when refresh fails");
        assert!(!second.fresh, "stale-served body must be marked not-fresh");
    }

    /// With the refresher running, an expired row is served at once without asking JustWatch, and the refresher is
    /// what replaces it; a row nobody asked for is never refreshed.
    #[tokio::test]
    async fn an_expired_row_is_served_at_once_and_refreshed_behind_it() {
        let source = Arc::new(fake(vec![item("tt1", "A", 0)], usize::MAX, false));
        let s = jw_state(source.clone(), Duration::ZERO);
        assert_eq!(s.refresh_due().await, 0, "nothing asked for, nothing to refresh");
        let first = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await.unwrap();
        assert!(first.fresh);
        let asked = source.calls.load(Ordering::SeqCst);
        let again = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await.unwrap();
        assert!(again.stale && again.body == first.body, "the kept row is served while it is refreshed");
        assert_eq!(source.calls.load(Ordering::SeqCst), asked, "an expired row waited on JustWatch");
        assert_eq!(s.refresh_due().await, 1);
        assert_eq!(source.calls.load(Ordering::SeqCst), asked + 1, "the refresher asked JustWatch again");
    }

    #[test]
    fn aggregation_floats_multi_service_titles() {
        // tt_multi is #2 on two services; tt_top is #1 on one. Sum of 1/(rank+1):
        // tt_multi = 1/2 + 1/2 = 1.0 ; tt_top = 1/1 = 1.0 → tie broken by id, but add a 3rd list to break.
        let l1 = vec![item("tt_top", "Top", 0), item("tt_multi", "Multi", 1)];
        let l2 = vec![item("tt_multi", "Multi", 1), item("tt_x", "X", 2)];
        let l3 = vec![item("tt_multi", "Multi", 3), item("tt_y", "Y", 0)];
        let agg = aggregate_inverse_rank(&[l1, l2, l3]);
        assert_eq!(agg[0].imdb, "tt_multi", "a title trending on 3 services floats to the top");
        // ranks are renumbered 0..n
        assert_eq!(agg[0].rank, 0);
    }

    #[test]
    fn catalog_entries_cover_providers_and_trending() {
        let entries = catalog_entries(selected_providers(), false);
        assert!(entries
            .iter()
            .any(|e| e.id == "jw-nfx" && e.type_ == "movie" && e.name == "Popular on Netflix"));
        assert!(entries.iter().any(|e| e.id == TRENDING_ID && e.type_ == "series"));
        // per type: N providers × (popular + new) + 1 trending
        let per_type = selected_providers().len() * 2 + 1;
        assert_eq!(entries.len(), per_type * 2);
    }

    #[test]
    fn every_catalog_entry_keeps_english_and_publishes_semantic_heading_data() {
        let entries = catalog_entries(selected_providers(), true);
        assert!(entries.iter().all(|entry| entry.heading.fallback == entry.name));
        let by = |id: &str, type_: &str| {
            entries
                .iter()
                .find(|entry| entry.id == id && entry.type_ == type_)
                .unwrap_or_else(|| panic!("missing {type_} {id}"))
        };
        assert_eq!(by(TRENDING_ID, "movie").heading.id, "atlas.catalog.trending_everywhere");
        assert!(by(TRENDING_ID, "movie").heading.args.is_empty());
        for (id, heading_id) in [
            ("jw-nfx", "atlas.catalog.popular_on"),
            ("jw-nfx-new", "atlas.catalog.new_on"),
            ("jw-nfx-leaving", "atlas.catalog.leaving_soon"),
            ("jw-nfx-coming", "atlas.catalog.coming_to"),
        ] {
            let entry = by(id, "series");
            assert_eq!(entry.heading.id, heading_id);
            assert_eq!(entry.heading.args.get("service").map(String::as_str), Some("Netflix"));
        }
    }

    #[test]
    fn arrivals_catalog_per_provider_is_named_from_the_provider() {
        let entries = catalog_entries(selected_providers(), false);
        // "New on Netflix" is derived from "Popular on Netflix" — adding a service needs only its
        // PROVIDERS row, no second name to keep in sync.
        assert!(entries
            .iter()
            .any(|e| e.id == "jw-nfx-new" && e.type_ == "movie" && e.name == "New on Netflix"));
        assert!(entries
            .iter()
            .any(|e| e.id == "jw-pmp-new" && e.type_ == "series" && e.name == "New on Paramount+"));
        // Every provider gets both rows, for both types.
        for p in selected_providers() {
            for t in STREMIO_TYPES {
                assert!(entries.iter().any(|e| e.id == p.id && e.type_ == t), "missing popular {} {t}", p.id);
                assert!(
                    entries.iter().any(|e| e.id == new_catalog_id(p) && e.type_ == t),
                    "missing new {} {t}",
                    p.id
                );
            }
        }
    }

    #[tokio::test]
    async fn a_provider_the_country_lacks_yields_no_row() {
        let fake = Arc::new(Fake {
            data: vec![item("tt1", "A", 0)],
            calls: AtomicUsize::new(0),
            fail_after: 9,
            new_calls: AtomicUsize::new(0),
            no_packages: AtomicBool::new(false),
            package_calls: AtomicUsize::new(0),
            empty_packages: std::sync::atomic::AtomicBool::new(false),
            popular_ok_first_only: false,
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            dwell: false,
            dwell_ms: 30,
        });
        let s = jw_state(fake.clone(), Duration::from_secs(60));
        // SkyShowtime (1773) isn't in the stub's country list — the row is absent, not empty-but-present,
        // and no upstream call is made for it.
        assert!(s.metas_json("jw-sst-new", "movie", "UY", selected_providers()).await.is_none());
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        // Paramount+ (531) is, so it resolves and fetches.
        assert!(s.metas_json("jw-pmp-new", "movie", "UY", selected_providers()).await.is_some());
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn resolve_catalog_distinguishes_popular_from_arrivals() {
        let ps = selected_providers();
        assert_eq!(resolve_catalog("jw-nfx", ps).map(|(p, n)| (p.code, n)), Some(("nfx", false)));
        assert_eq!(resolve_catalog("jw-nfx-new", ps).map(|(p, n)| (p.code, n)), Some(("nfx", true)));
        assert!(resolve_catalog("jw-bogus", ps).is_none());
        assert!(resolve_catalog("jw-bogus-new", ps).is_none());
    }

    /// JustWatch is asked for the New rows only, and only when they are on: Popular and Trending Everywhere never
    /// reach it, not even for the country's package list.
    #[tokio::test]
    async fn justwatch_is_asked_for_new_rows_only_and_only_when_on() {
        let source = Arc::new(fake(vec![item("tt1", "A", 0)], usize::MAX, false));
        let on = jw_state(source.clone(), Duration::from_secs(60));
        let _ = on.metas_json("jw-nfx", "movie", "US", selected_providers()).await;
        let _ = on.metas_json(TRENDING_ID, "series", "US", selected_providers()).await;
        assert_eq!(source.calls.load(Ordering::SeqCst), 0, "a Popular or Trending row asked JustWatch");
        assert_eq!(source.package_calls.load(Ordering::SeqCst), 0, "a packages lookup no New row needed");

        let off = CatalogState::new(source.clone(), Duration::from_secs(60));
        let r = off.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await.unwrap();
        assert_eq!(source.new_calls.load(Ordering::SeqCst), 0, "JUSTWATCH_NEW_ROWS is off by default");
        assert_eq!(source.package_calls.load(Ordering::SeqCst), 0);
        assert!(!r.body.contains("tt1"), "{}", r.body);

        let _ = on.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await;
        assert_eq!(source.new_calls.load(Ordering::SeqCst), 1, "with it on, the New row reads JustWatch");
    }

    #[tokio::test]
    async fn arrivals_id_routes_to_new_titles_not_popular() {
        // Keep the Fake so the test can read which arm ran — no test-only hook in production code.
        let fake = Arc::new(Fake {
            data: vec![item("tt1", "A", 0)],
            calls: AtomicUsize::new(0),
            fail_after: 9,
            new_calls: AtomicUsize::new(0),
            no_packages: AtomicBool::new(false),
            package_calls: AtomicUsize::new(0),
            empty_packages: std::sync::atomic::AtomicBool::new(false),
            popular_ok_first_only: false,
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            dwell: false,
            dwell_ms: 30,
        });
        let s = jw_state(fake.clone(), Duration::from_secs(60));
        // The arrivals row must not silently serve the Popular chart — that would look plausible and be wrong.
        let r = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await;
        assert!(r.is_some());
        assert_eq!(fake.new_calls.load(Ordering::SeqCst), 1);

        let _ = s.metas_json("jw-nfx", "movie", "US", selected_providers()).await;
        assert_eq!(fake.new_calls.load(Ordering::SeqCst), 1, "the Popular row must not hit new_titles");
    }

    #[test]
    fn empty_provider_set_yields_no_catalog_entries() {
        assert!(catalog_entries(&[], true).is_empty());
    }

    #[test]
    fn leaving_and_coming_rows_exist_only_with_movie_of_the_night_and_resolve_to_their_service() {
        let entries = catalog_entries(selected_providers(), true);
        assert!(entries.iter().any(|e| e.id == "jw-nfx-leaving" && e.name == "Leaving Netflix Soon"));
        assert!(entries.iter().any(|e| e.id == "jw-hlu-coming" && e.name == "Coming to Hulu"));
        assert!(!catalog_entries(selected_providers(), false).iter().any(|e| e.id.ends_with(LEAVING_SUFFIX)));
        let ps = selected_providers();
        assert_eq!(resolve_soon("jw-dnp-coming", ps).map(|(p, s)| (p.code, s)), Some(("dnp", Soon::Coming)));
        assert_eq!(
            resolve_soon("jw-nfx-leaving", ps).map(|(p, s)| (p.code, s)),
            Some(("nfx", Soon::Leaving))
        );
        assert!(resolve_soon("jw-nfx", ps).is_none());
        assert!(resolve_catalog("jw-nfx-leaving", ps).is_none(), "a leaving row is never a JustWatch row");
    }

    /// The aggregate row is a union over the install's OWN provider selection, so the selection is
    /// part of what the value is. Without it in the key, whichever install warmed the entry won for
    /// the whole 6h TTL: a Netflix-only chart was served verbatim to someone who picked four
    /// services, and a four-service chart to someone who picked one — titles they cannot stream.
    #[tokio::test]
    async fn the_aggregate_row_is_keyed_by_the_install_s_providers() {
        let s = state(vec![item("tt1", "A", 0)], Duration::from_secs(3600), usize::MAX);
        let one: Vec<&'static Provider> = vec![provider_by_code("nfx").unwrap()];
        let two: Vec<&'static Provider> =
            vec![provider_by_code("nfx").unwrap(), provider_by_code("mxx").unwrap()];

        let a = s.metas_json(TRENDING_ID, "movie", "US", &one).await.unwrap();
        let b = s.metas_json(TRENDING_ID, "movie", "US", &two).await.unwrap();
        assert!(a.fresh && b.fresh);
        assert!(s.cache_len() >= 2, "two different selections shared one entry");

        // Same SIZE, different membership — the case that matters and the one a count-based key
        // gets wrong. Keying on `codes.len()` passes everything above while serving a Netflix
        // install's chart to an HBO Max install, which is the whole bug.
        let nfx_only: Vec<&'static Provider> = vec![provider_by_code("nfx").unwrap()];
        let mxx_only: Vec<&'static Provider> = vec![provider_by_code("mxx").unwrap()];
        let before = s.cache_len();
        let _ = s.metas_json(TRENDING_ID, "series", "US", &nfx_only).await.unwrap();
        let mid = s.cache_len();
        let _ = s.metas_json(TRENDING_ID, "series", "US", &mxx_only).await.unwrap();
        assert!(
            s.cache_len() > mid && mid > before,
            "two same-size selections with different members shared a cache entry"
        );

        // ...and the selection is a SET: order must not split the cache into duplicates.
        let reordered: Vec<&'static Provider> =
            vec![provider_by_code("mxx").unwrap(), provider_by_code("nfx").unwrap()];
        let before = s.cache_len();
        let c = s.metas_json(TRENDING_ID, "movie", "US", &reordered).await.unwrap();
        assert!(c.fresh);
        assert_eq!(s.cache_len(), before, "reordering the same selection split the cache");
    }

    /// A package lookup that fails must not send an unvalidated code upstream. JustWatch does not
    /// reject a code it doesn't recognise — it returns the country's whole chart — so guessing
    /// published everything under one service's name, and the non-empty response meant the
    /// "0 usable items" schema-change guard never fired either.
    #[tokio::test]
    async fn an_unresolvable_provider_is_never_guessed() {
        let fake = Arc::new(fake(vec![item("tt1", "A", 0)], usize::MAX, true));
        let s = jw_state(fake.clone(), Duration::from_secs(60));
        let r = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await;

        // Never a guessed code: JustWatch does not reject one it doesn't know, it returns the
        // country's whole chart, so a guess publishes everything under one service's name.
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0, "an unresolved code was sent upstream anyway");
        // ...and it degrades rather than 404ing a catalog the manifest advertises — the manifest
        // promises the row, and a lookup we could not make is a refresh failure, not a missing route.
        let r = r.expect("an advertised row must not 404 because the upstream was unreachable");
        assert!(!r.fresh, "a failed lookup was reported as a fresh answer");
        assert!(r.body.contains(r#""metas":[]"#), "{}", r.body);
    }

    /// ...while a country that genuinely does not carry the service still has NO row — absent, not
    /// empty-but-present. The two look identical at the call site and must not be conflated.
    #[tokio::test]
    async fn a_service_the_country_lacks_still_has_no_row() {
        let s = state(vec![item("tt1", "A", 0)], Duration::from_secs(60), usize::MAX);
        // SkyShowtime (1773) isn't in the stub's package list, which IS resolvable.
        assert!(s.metas_json("jw-sst-new", "movie", "UY", selected_providers()).await.is_none());
    }

    /// A catalog with TMDB's lists behind its rows, and a JustWatch that fails everything, so a row that still
    /// reached it would show.
    fn tmdb_state(rows: Arc<Tmdb>, ttl: Duration) -> CatalogState {
        CatalogState::new(Arc::new(fake(Vec::new(), 0, true)), ttl).with_tmdb(rows)
    }

    fn show(tmdb: u32, imdb: &str) -> motn::Show {
        motn::Show {
            series: false,
            tmdb,
            imdb: Some(imdb.into()),
            title: format!("Kept {tmdb}"),
            year: None,
            rating: None,
            at: None,
        }
    }

    fn ids(body: &str) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        v["metas"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_owned()).collect()
    }

    fn provider(code: &str) -> &'static Provider {
        provider_by_code(code).unwrap()
    }

    /// "Popular on <service>" is the service's own Top 10, then TMDB's most popular titles streaming on it in the
    /// country with a subscription, less what the Top 10 holds, with TMDB's posters.
    #[tokio::test]
    async fn a_popular_row_is_the_top_10_then_tmdbs_popular_titles_on_the_service() {
        let rows = Arc::new(Tmdb {
            popular: vec![vec![listed(7, "Seven"), listed(1, "One again")], vec![listed(9, "Nine")]],
            ..Tmdb::default()
        });
        let motn = Motn::new(None, None);
        motn.keep_for_test(provider("atp"), "UY", vec![show(1, "tt1")], Vec::new());
        let s = tmdb_state(rows.clone(), Duration::from_secs(3600)).with_motn(Arc::new(motn));
        let r = s.metas_json("jw-atp", "movie", "UY", selected_providers()).await.unwrap();
        assert!(r.fresh);
        assert_eq!(ids(&r.body), ["tt1", "tmdb:7", "tmdb:9"]);
        assert!(r.body.contains(r#""poster":"https://image.tmdb.org/t/p/w342/7.jpg""#), "{}", r.body);
        let asked = rows.asked();
        assert_eq!(asked.len(), 2, "TMDB lists two pages: {asked:?}");
        assert!(
            asked[0].contains(
                "watch_region=UY&with_watch_providers=350%7C2552&with_watch_monetization_types=flatrate\
                 &sort_by=popularity.desc"
            ),
            "{asked:?}"
        );
    }

    /// A row pages on with `skip` as deep as TMDB lists the service: each block reads TMDB's next pages, a page
    /// already read is not asked again, and past TMDB's last page the row ends.
    #[tokio::test]
    async fn a_popular_row_pages_as_deep_as_tmdb_lists_it() {
        let pages: Vec<Vec<Listed>> =
            (1..=12).map(|p| (0..20).map(|i| listed(p * 100 + i, "T")).collect()).collect();
        let rows = Arc::new(Tmdb { popular: pages, ..Tmdb::default() });
        let s = tmdb_state(rows.clone(), Duration::from_secs(3600));
        let page = |skip: usize| {
            let s = &s;
            async move {
                let r = s.metas_page("jw-nfx", "movie", "US", selected_providers(), skip).await.unwrap();
                ids(&page_of(&r.body, skip))
            }
        };
        let first = page(0).await;
        assert_eq!((first.len(), first[0].as_str()), (100, "tmdb:100"));
        let second = page(100).await;
        assert_eq!((second.len(), second[0].as_str()), (100, "tmdb:600"));
        let third = page(200).await;
        assert_eq!((third.len(), third[0].as_str()), (40, "tmdb:1100"));
        assert!(page(240).await.is_empty(), "past TMDB's last page the row ends");
        assert_eq!(rows.asked().len(), 12, "each of TMDB's pages is asked once: {:?}", rows.asked());
    }

    /// "Trending Everywhere" is the selected services' Top 10s ranked together, then TMDB's trending titles of the
    /// week that stream on one of them in the country — a title streaming elsewhere, or only to rent, is left out.
    #[tokio::test]
    async fn trending_everywhere_is_the_top_10s_then_what_trends_on_the_services_here() {
        let offers = |country: &str, id: i64| HashMap::from([(country.to_owned(), vec![id])]);
        let rows = Arc::new(Tmdb {
            trending: vec![vec![listed(5, "Here"), listed(6, "Finland only"), listed(1, "Charting")]],
            offers: HashMap::from([(5, offers("UY", 337)), (6, offers("FI", 8)), (1, offers("UY", 8))]),
            ..Tmdb::default()
        });
        let motn = Motn::new(None, None);
        motn.keep_for_test(provider("nfx"), "UY", vec![show(1, "tt1"), show(2, "tt2")], Vec::new());
        motn.keep_for_test(provider("dnp"), "UY", vec![show(2, "tt2")], Vec::new());
        let s = tmdb_state(rows.clone(), Duration::from_secs(3600)).with_motn(Arc::new(motn));
        let r = s.metas_json(TRENDING_ID, "movie", "UY", &[provider("nfx"), provider("dnp")]).await.unwrap();
        assert!(r.fresh);
        assert_eq!(ids(&r.body), ["tt2", "tt1", "tmdb:5"], "a title charting on both services leads");
    }

    /// A partial union must not be PINNED as the complete one — that turned "Trending Everywhere" into a stub for
    /// 6h plus an hour of CDN with /health green. It is served (better than an empty row) but not cached.
    #[tokio::test]
    async fn a_partial_union_is_served_but_never_pinned() {
        let rows = Arc::new(Tmdb {
            trending: vec![vec![listed(5, "Here"), listed(6, "Unknown")]],
            offers: HashMap::from([(5, HashMap::from([("US".to_owned(), vec![8])]))]),
            fail_offers: [6].into(),
            ..Tmdb::default()
        });
        let s = tmdb_state(rows, Duration::from_secs(3600));
        let r = s
            .metas_json(TRENDING_ID, "movie", "US", selected_providers())
            .await
            .expect("a partial union still beats an empty row");
        assert!(!r.fresh, "a partial union was published as the complete one");
        assert!(!s.fresh(), "/health stayed green while a lookup failed");
        assert!(r.body.contains("tmdb:5"), "a partial union was served as an empty row: {}", r.body);
        assert_eq!(s.cache_len(), 0, "a partial union was pinned in the cache");
    }

    /// ...and a complete union still caches, so a healthy row costs one fan-out, not one per request.
    #[tokio::test]
    async fn a_complete_union_is_cached() {
        let rows = Arc::new(Tmdb {
            trending: vec![vec![listed(5, "Here")]],
            offers: HashMap::from([(5, HashMap::from([("US".to_owned(), vec![8])]))]),
            ..Tmdb::default()
        });
        let s = tmdb_state(rows.clone(), Duration::from_secs(3600));
        let r = s.metas_json(TRENDING_ID, "movie", "US", selected_providers()).await.unwrap();
        assert!(r.fresh && r.body.contains("tmdb:5"), "{}", r.body);
        let after = rows.asked().len();
        let _ = s.metas_json(TRENDING_ID, "movie", "US", selected_providers()).await;
        assert_eq!(rows.asked().len(), after, "a healthy row re-fanned out");
    }

    /// The health flag is what /health reports (ADDON-02), and it is a different field from the
    /// per-response `fresh`. Nothing asserted it: the line clearing it could be deleted outright and
    /// the whole suite still passed.
    #[tokio::test]
    async fn a_failed_refresh_clears_the_health_flag() {
        let rows = Arc::new(Tmdb { popular: vec![vec![listed(5, "Here")]], ..Tmdb::default() });
        rows.fail.store(true, Ordering::SeqCst);
        let s = tmdb_state(rows, Duration::from_secs(3600));
        assert!(s.fresh(), "starts optimistic");

        let _ = s.metas_json("jw-nfx", "movie", "US", selected_providers()).await;
        assert!(!s.fresh(), "an upstream failure left /health reporting ok");
    }

    /// With `JUSTWATCH_NEW_ROWS` off, "New on <service>" is what was added to it — and when nothing fresh was, the
    /// service's recent releases from TMDB, released by today. JustWatch is asked nothing either way.
    #[tokio::test]
    async fn a_new_row_is_the_additions_else_the_services_recent_releases() {
        let rows = Arc::new(Tmdb { recent: vec![vec![listed(30, "Released")]], ..Tmdb::default() });
        let motn = Motn::new(None, None);
        motn.keep_for_test(provider("nfx"), "UY", Vec::new(), vec![show(20, "tt20")]);
        motn.keep_for_test(provider("dnp"), "UY", Vec::new(), Vec::new());
        let justwatch = Arc::new(fake(vec![item("tt1", "A", 0)], usize::MAX, false));
        let s = CatalogState::new(justwatch.clone(), Duration::from_secs(3600))
            .with_tmdb(rows.clone())
            .with_motn(Arc::new(motn));

        let added = s.metas_json("jw-nfx-new", "movie", "UY", selected_providers()).await.unwrap();
        assert_eq!(ids(&added.body), ["tt20"]);
        assert!(rows.asked().is_empty(), "fresh additions are the whole row: {:?}", rows.asked());

        let recent = s.metas_json("jw-dnp-new", "movie", "UY", selected_providers()).await.unwrap();
        assert_eq!(ids(&recent.body), ["tmdb:30"]);
        let today = crate::tmdb::civil((crate::tmdb::now_secs() / 86_400) as i64);
        let asked = rows.asked();
        assert!(
            asked[0].contains("with_watch_providers=337&")
                && asked[0].ends_with(&format!(
                    "&sort_by=primary_release_date.desc&primary_release_date.lte={today}"
                )),
            "{asked:?}"
        );
        assert_eq!(
            justwatch.calls.load(Ordering::SeqCst) + justwatch.package_calls.load(Ordering::SeqCst),
            0
        );
    }

    /// An empty package list is a transient or a schema change, not a market that carries nothing —
    /// every JustWatch country carries Netflix, and everything that really produces `Ok(vec![])` is a
    /// 200 we should not believe. Caching it pinned the country dead for the process lifetime: 14
    /// rows 404ing from a manifest that advertises them, with only a restart to clear it.
    #[tokio::test]
    async fn an_empty_package_list_is_not_pinned() {
        let mut f = fake(vec![item("tt1", "A", 0)], usize::MAX, false);
        f.empty_packages = std::sync::atomic::AtomicBool::new(true);
        let fake = Arc::new(f);
        let s = jw_state(fake.clone(), Duration::from_secs(3600));

        // During the blip the row degrades rather than 404ing a catalog the manifest advertises.
        let r = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await;
        assert!(r.is_some_and(|r| !r.fresh), "an unusable package answer 404'd an advertised row");

        // Upstream recovers — and the next request must actually recover with it.
        fake.empty_packages.store(false, Ordering::SeqCst);
        let r = s
            .metas_json("jw-nfx-new", "movie", "US", selected_providers())
            .await
            .expect("the row must come back");
        assert!(r.fresh, "the empty answer was pinned; the country stayed dead after recovery");
        assert!(s.fresh(), "/health stayed degraded after upstream recovered");
    }

    /// Bounding the fan-out PER REQUEST is not a bound on the process. The caller picks the cache
    /// key — country × provider subset is ~171k distinct keys — so every request is its own miss
    /// with its own single-flight gate and nothing coalesces. ~1,000 concurrent GETs still reached
    /// ~4,000 simultaneous upstream calls, which is what got this host 403'd. Upstream cares about
    /// the total, so the total is what has to be capped.
    #[tokio::test]
    async fn upstream_concurrency_is_capped_across_requests() {
        let mut f = fake(vec![item("tt1", "A", 0)], usize::MAX, false);
        f.dwell = true;
        let fake = Arc::new(f);
        let s = Arc::new(jw_state(fake.clone(), Duration::from_secs(3600)));

        // Distinct countries ⇒ distinct keys ⇒ no coalescing, exactly the attacker's shape.
        let mut set = JoinSet::new();
        for i in 0..40 {
            let s = Arc::clone(&s);
            let country = format!("{}{}", (b'A' + (i / 26) as u8) as char, (b'A' + (i % 26) as u8) as char);
            set.spawn(async move {
                let _ = s.metas_json("jw-nfx-new", "movie", &country, selected_providers()).await;
            });
        }
        while set.join_next().await.is_some() {}

        let peak = fake.peak.load(Ordering::SeqCst);
        assert!(peak > 1, "the probe never overlapped, so it proves nothing (peak {peak})");
        // A LITERAL ceiling, not the constant: `peak <= MAX_UPSTREAM_INFLIGHT` moves its own
        // goalpost, so raising the cap to 100_000 — removing the protection that exists because
        // this host was 403'd — passed every test. The literal has to be the cap itself, too: at
        // `<= 16` a doubling of the concurrency against that same host still passed both of these.
        assert!(peak <= 8, "{peak} simultaneous upstream calls — the process-wide cap is not holding");
    }

    /// The single-flight map was insert-only: one entry per key ever requested, kept for the life of
    /// the process. Cheap per entry, but the same unbounded shape as the row cache.
    #[tokio::test]
    async fn the_single_flight_map_does_not_accumulate_keys() {
        let s = state(vec![item("tt1", "A", 0)], Duration::from_secs(3600), usize::MAX);
        for i in 0..40 {
            let country = format!("{}{}", (b'A' + (i / 26) as u8) as char, (b'A' + (i % 26) as u8) as char);
            let _ = s.metas_json("jw-nfx-new", "movie", &country, selected_providers()).await;
        }
        assert_eq!(s.inflight_len(), 0, "{} single-flight gates outlived their requests", s.inflight_len());
        assert_eq!(s.cache_len(), 40, "the rows themselves should still be cached");
    }

    /// ...but a gate still in USE must survive the sweep.
    ///
    /// Removing it unconditionally is subtly wrong rather than obviously wrong: a waiter holds its
    /// own `Arc`, so it keeps working, and the call count and ordering come out identical — which is
    /// why asserting either proves nothing. What changes is that the map stops describing reality:
    /// the entry disappears while a request is still behind it, and the next arrival builds a second
    /// gate for a key that already has one. So the assertion has to be made DURING the burst.
    #[tokio::test]
    async fn a_gate_still_in_use_is_not_swept() {
        // fail_after 0 ⇒ every fetch fails, so nothing is cached and every waiter really does run.
        let mut f = fake(vec![item("tt1", "A", 0)], 0, false);
        f.dwell = true;
        f.dwell_ms = 300;
        let fake = Arc::new(f);
        let s = Arc::new(jw_state(fake.clone(), Duration::from_secs(3600)));

        let mut set = JoinSet::new();
        for _ in 0..3 {
            let s = Arc::clone(&s);
            set.spawn(async move { s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await });
        }

        // Past the FIRST request's completion, so a sweep has run, but well inside the second — two
        // requests are still queued on that gate. The first holds it for TWO upstream calls (the
        // country's package list, then the chart), so it runs ~600ms; the rest find packages cached
        // and take ~300ms each.
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert_eq!(
            s.inflight_len(),
            1,
            "the gate was swept while requests were still behind it, so the next arrival would build a second one"
        );

        while set.join_next().await.is_some() {}
        assert_eq!(s.inflight_len(), 0, "the gate outlived the last request");
    }

    /// The coalescing itself, on the happy path: eight concurrent misses on one key are one fetch.
    #[tokio::test]
    async fn concurrent_misses_on_one_key_make_one_fetch() {
        let mut f = fake(vec![item("tt1", "A", 0)], usize::MAX, false);
        f.dwell = true;
        f.dwell_ms = 200;
        let fake = Arc::new(f);
        let s = Arc::new(jw_state(fake.clone(), Duration::from_secs(3600)));

        let mut set = JoinSet::new();
        for _ in 0..8 {
            let s = Arc::clone(&s);
            set.spawn(async move { s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await });
        }
        while set.join_next().await.is_some() {}

        assert_eq!(fake.calls.load(Ordering::SeqCst), 1, "the single-flight gate stopped coalescing");
        assert_eq!(s.inflight_len(), 0, "the gate was not swept once everyone left");
    }

    /// A country whose lookup could not COMPLETE is backed off, so a sustained outage costs one
    /// attempt per country per minute instead of one per request — each of which takes an upstream
    /// permit and waits out the full client timeout.
    #[tokio::test]
    async fn an_unreachable_country_is_not_re_asked_every_request() {
        // `no_packages` makes the packages lookup return Err — "could not ask", the expensive case.
        let f = Arc::new(fake(vec![item("tt1", "A", 0)], usize::MAX, true));
        let s = jw_state(f.clone(), Duration::from_secs(3600));
        for _ in 0..10 {
            assert!(s.metas_json("jw-nfx-new", "movie", "ZZ", selected_providers()).await.is_some());
        }
        assert_eq!(
            f.package_calls.load(Ordering::SeqCst),
            1,
            "the country was re-asked on every request; each one takes a permit and waits out the client timeout"
        );
        assert_eq!(s.package_failures(), 1);
    }

    /// The suspect window is the CACHE TTL, not a constant. Hardcoding six hours there passed every
    /// test, and the window is the whole point of the signal: inside it a short row is still being
    /// served, past it the row has been refetched and the claim would be stale.
    #[tokio::test]
    async fn the_suspect_window_follows_the_cache_ttl() {
        struct Aged(Duration);
        #[async_trait]
        impl TrendingSource for Aged {
            async fn popular(
                &self,
                _: &str,
                _: ObjectType,
                _: &str,
                _: &str,
            ) -> Result<Vec<TrendingItem>, ()> {
                Err(())
            }
            async fn new_titles(&self, _: &str, _: ObjectType, _: &str) -> Result<Vec<TrendingItem>, ()> {
                Err(())
            }
            async fn packages(&self, _: &str) -> Result<Vec<(i64, String)>, ()> {
                Err(())
            }
            fn last_schema_break_age(&self) -> Option<Duration> {
                Some(self.0)
            }
        }

        // A break an hour old is inside a 6h cache and outside a 10-minute one. Same source, same
        // age; only the TTL differs, so nothing but the TTL comparison can produce both answers.
        let hour = Duration::from_secs(3600);
        assert!(jw_state(Arc::new(Aged(hour)), Duration::from_secs(6 * 3600)).schema_suspect());
        assert!(!jw_state(Arc::new(Aged(hour)), Duration::from_secs(600)).schema_suspect());

        // Never seen is never suspect, whatever the TTL.
        struct Clean;
        #[async_trait]
        impl TrendingSource for Clean {
            async fn popular(
                &self,
                _: &str,
                _: ObjectType,
                _: &str,
                _: &str,
            ) -> Result<Vec<TrendingItem>, ()> {
                Err(())
            }
            async fn new_titles(&self, _: &str, _: ObjectType, _: &str) -> Result<Vec<TrendingItem>, ()> {
                Err(())
            }
            async fn packages(&self, _: &str) -> Result<Vec<(i64, String)>, ()> {
                Err(())
            }
        }
        assert!(!jw_state(Arc::new(Clean), Duration::from_secs(6 * 3600)).schema_suspect());
    }

    /// The backoff must EXPIRE. Blocking a country until restart is the exact failure the empty-list
    /// path is written to avoid — 14 provider rows 404ing from a manifest that advertises them —
    /// and deleting the elapsed check left every test passing.
    #[tokio::test]
    async fn a_backed_off_country_is_retried_once_the_window_passes() {
        let f = Arc::new(fake(vec![item("tt1", "A", 0)], usize::MAX, true));
        let s = jw_state(f.clone(), Duration::from_secs(3600));
        let _ = s.metas_json("jw-nfx-new", "movie", "ZZ", selected_providers()).await;
        assert_eq!(f.package_calls.load(Ordering::SeqCst), 1);

        // Blocked while the window holds.
        let _ = s.metas_json("jw-nfx-new", "movie", "ZZ", selected_providers()).await;
        assert_eq!(f.package_calls.load(Ordering::SeqCst), 1, "the window is not blocking at all");

        // Age the record past the window rather than sleeping a minute.
        s.packages_failed
            .lock()
            .unwrap()
            .insert("ZZ".to_owned(), Instant::now() - FAILED_PACKAGES_TTL - Duration::from_secs(1));
        let _ = s.metas_json("jw-nfx-new", "movie", "ZZ", selected_providers()).await;
        assert_eq!(
            f.package_calls.load(Ordering::SeqCst),
            2,
            "the country stayed blocked past the window — that is 'dead until restart' again"
        );
    }

    /// ...and a country that recovers must not carry its block around. The record is dropped on the
    /// success, so the next failure starts a fresh window instead of inheriting an expired one.
    #[tokio::test]
    async fn a_recovered_country_drops_its_failure_record() {
        let f = Arc::new(fake(vec![item("tt1", "A", 0)], usize::MAX, true));
        let s = jw_state(f.clone(), Duration::from_secs(3600));
        let _ = s.metas_json("jw-nfx-new", "movie", "ZZ", selected_providers()).await;
        assert_eq!(s.package_failures(), 1);

        // Upstream comes back, and the window is over.
        f.no_packages.store(false, Ordering::SeqCst);
        s.packages_failed
            .lock()
            .unwrap()
            .insert("ZZ".to_owned(), Instant::now() - FAILED_PACKAGES_TTL - Duration::from_secs(1));
        let _ = s.metas_json("jw-nfx-new", "movie", "ZZ", selected_providers()).await;
        assert_eq!(s.package_failures(), 0, "the failure record outlived the failure");
    }

    /// ...but an EMPTY list is not backed off. It is a fast, cheap, nonsense answer rather than the
    /// 8s timeout the backoff exists to stop repeating, and this is the path that must recover the
    /// instant upstream does — pinning it is what left 14 provider rows 404ing until a restart.
    #[tokio::test]
    async fn an_empty_package_list_is_retried_immediately() {
        let f = Arc::new(fake(vec![item("tt1", "A", 0)], usize::MAX, false));
        f.empty_packages.store(true, Ordering::SeqCst);
        let s = jw_state(f.clone(), Duration::from_secs(3600));
        for _ in 0..5 {
            let _ = s.metas_json("jw-nfx-new", "movie", "US", selected_providers()).await;
        }
        assert_eq!(f.package_calls.load(Ordering::SeqCst), 5, "an empty answer was backed off");
        assert_eq!(s.package_failures(), 0, "an empty answer must not enter the failure map");
    }

    /// A cold burst must end with every row COMPLETE and CACHED. Capping upstream concurrency is
    /// worth latency; it is not worth empty rows. A 2s shed on the permit was tried and turned the
    /// same burst into 13 fresh / 75 empty / 8 cached — and because almost nothing cached, the next
    /// wave repeated the fan-out, keeping exactly the upstream pressure the cap exists to remove.
    #[tokio::test]
    async fn a_cold_burst_ends_up_complete_and_cached() {
        // Every answer takes 300ms, so 24 cold rows queue for seconds: no shed or deadline may cut them off.
        let rows = Arc::new(Tmdb {
            popular: vec![vec![listed(42, "A")]],
            dwell: Duration::from_millis(300),
            ..Tmdb::default()
        });
        let s = Arc::new(tmdb_state(rows, Duration::from_secs(3600)));

        let mut set = JoinSet::new();
        for i in 0..24 {
            let s = Arc::clone(&s);
            let country = format!("{}{}", (b'A' + (i / 26) as u8) as char, (b'A' + (i % 26) as u8) as char);
            set.spawn(async move {
                s.metas_json("jw-nfx", "movie", &country, selected_providers())
                    .await
                    .map(|r| (r.fresh, r.body.contains("tmdb:42")))
            });
        }
        let mut fresh = 0;
        let mut empty = 0;
        while let Some(j) = set.join_next().await {
            match j.unwrap() {
                Some((true, _)) => fresh += 1,
                Some((_, false)) => empty += 1,
                _ => {}
            }
        }
        assert_eq!(empty, 0, "{empty} of 24 cold rows came back empty");
        assert_eq!(fresh, 24, "only {fresh} of 24 cold rows were complete enough to cache");
        assert_eq!(s.cache_len(), 24, "the cache did not fill, so the next wave re-fans out");
        assert!(s.fresh(), "/health went degraded from this server's own queueing");
    }

    /// Every upstream call site takes a permit — not just the aggregate. The concurrency test could
    /// only ever observe `popular`, so three of the four sites were structurally invisible to it.
    #[tokio::test]
    async fn every_upstream_call_site_takes_a_permit() {
        let mut f = fake(vec![item("tt1", "A", 0)], usize::MAX, false);
        f.dwell = true;
        let fake = Arc::new(f);
        let s = Arc::new(jw_state(fake.clone(), Duration::from_secs(3600)));

        // Arrivals rows go through new_titles; package lookups through packages(). Both are tracked.
        let mut set = JoinSet::new();
        for i in 0..24 {
            let s = Arc::clone(&s);
            let country = format!("{}{}", (b'A' + (i / 26) as u8) as char, (b'A' + (i % 26) as u8) as char);
            set.spawn(async move {
                let _ = s.metas_json("jw-nfx-new", "movie", &country, selected_providers()).await;
            });
        }
        while set.join_next().await.is_some() {}

        let peak = fake.peak.load(Ordering::SeqCst);
        assert!(peak > 1, "the probe never overlapped (peak {peak})");
        assert!(
            peak <= 8,
            "{peak} concurrent upstream calls on the arrivals/packages paths — those permits are \
             not being taken"
        );
    }
}
